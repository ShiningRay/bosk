//! status 扫描（issue #12，docs/plan.md §6.2「status 扫描」）。
//!
//! 两套实现映射到同一 [`StatusEntry`] 统一模型：
//! - [`StatusImpl::GitCli`]：`git -C <repo> --no-optional-locks status
//!   --porcelain=v2 -z --untracked-files=normal`，argv 数组零 shell 拼接，
//!   解析 `1`/`2`/`u`/`?`/`!` 记录（`#` head 行仅在 `--branch` 下出现，
//!   遇到即跳过）；Windows 上复用 cat-file 池的「真 git」直连解析
//!   （`crate::proc::resolve_direct_git`）绕开 cmd\git.exe 包装进程。
//! - [`StatusImpl::Gix`]：gix status 平台（HEAD 树 vs index 与 index vs
//!   worktree 并行），映射到同一模型；rename 跟踪与 git CLI 默认对齐
//!   （tree-index 侧 `status.renames` 默认开启，index-worktree 侧关闭）。
//!
//! porcelain v2 -z 的字节布局（git 2.55.windows.3 实测）：字段仍以空格
//! 分隔，记录之间以 NUL 分隔，路径不加引号（原样字节，可含空格/中文）；
//! type-2 rename/copy 记录在 path 之后跟 `<NUL>origPath<NUL>`。
//!
//! 已知边界（如实透出，不掩盖）：
//! - 路径以 lossy UTF-8 解码成 `String`；非 UTF-8 路径会引入 U+FFFD。
//! - CLI 默认不检测工作区（未暂存）rename——表现为 deleted + untracked
//!   两条记录；gix 默认配置（rewrites=None）行为一致，集合可比。
//! - 子模块 untracked-content 位（`SU..` 第三位）来自 CLI 的 dirwalk，
//!   gix 侧由 submodule `changes` 里的 Untracked 条目归纳。

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use gix::ThreadSafeRepository;
use gix::diff::index::Change as TreeIndexChange;
use gix::status::{self as gix_status, index_worktree};

use crate::error::{EngineError, EngineErrorKind, EngineResult};

// ---------------------------------------------------------------------------
// 统一模型
// ---------------------------------------------------------------------------

/// porcelain v2 XY 单字符状态（index 位 / worktree 位各自取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StatusState {
    /// `M`：内容或 mode 变化。
    Modified,
    /// `T`：类型变化（blob ↔ symlink ↔ gitlink）。
    TypeChanged,
    /// `A`：新增。
    Added,
    /// `D`：删除。
    Deleted,
    /// `R`：重命名。
    Renamed,
    /// `C`：复制。
    Copied,
    /// `U`：该侧处于未合并（冲突）状态（仅 `u` 记录的 XY 出现）。
    Unmerged,
}

impl StatusState {
    fn from_char(c: u8) -> Option<Self> {
        match c {
            b'M' => Some(Self::Modified),
            b'T' => Some(Self::TypeChanged),
            b'A' => Some(Self::Added),
            b'D' => Some(Self::Deleted),
            b'R' => Some(Self::Renamed),
            b'C' => Some(Self::Copied),
            b'U' => Some(Self::Unmerged),
            _ => None,
        }
    }

    fn parse_xy(xy: &[u8]) -> EngineResult<(Option<Self>, Option<Self>)> {
        if xy.len() != 2 {
            return Err(malformed("XY field", xy));
        }
        let parse = |c: u8| -> EngineResult<Option<Self>> {
            if c == b'.' {
                Ok(None)
            } else {
                Self::from_char(c)
                    .map(Some)
                    .ok_or_else(|| malformed("XY char", &[c]))
            }
        };
        Ok((parse(xy[0])?, parse(xy[1])?))
    }
}

/// 条目主分类（UI 展示分组用；由 index/worktree 状态推导）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StatusKind {
    Modified,
    TypeChanged,
    Added,
    Deleted,
    Renamed,
    Copied,
    Unmerged,
    Untracked,
    Ignored,
}

/// 子模块状态（porcelain v2 `sub` 字段 `S<C|U|.><M|.><U|.>` 的结构化展开；
/// `StatusEntry::submodule` 为 `None` 表示非子模块）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SubmoduleState {
    /// 检出的 HEAD 与主仓 index 记录的 gitlink 不同（有新提交）。
    pub commit_differs: bool,
    /// 子模块工作区有已跟踪文件的改动。
    pub content_modified: bool,
    /// 子模块工作区有未跟踪内容。
    pub has_untracked: bool,
    /// 子模块自身处于合并冲突状态。
    pub conflict: bool,
}

impl SubmoduleState {
    /// 解析 porcelain v2 `sub` 字段（形如 `N...` / `SC..` / `S.M.`）。
    fn parse(field: &[u8]) -> EngineResult<Option<Self>> {
        match field.first() {
            Some(b'N') => Ok(None),
            Some(b'S') => {
                if field.len() != 4 {
                    return Err(malformed("submodule status field", field));
                }
                let commit = match field[1] {
                    b'.' => (false, false),
                    b'C' => (true, false),
                    b'U' => (false, true),
                    c => return Err(malformed("submodule commit char", &[c])),
                };
                let content_modified = match field[2] {
                    b'.' => false,
                    b'M' => true,
                    c => return Err(malformed("submodule content char", &[c])),
                };
                let has_untracked = match field[3] {
                    b'.' => false,
                    b'U' => true,
                    c => return Err(malformed("submodule untracked char", &[c])),
                };
                Ok(Some(Self {
                    commit_differs: commit.0,
                    conflict: commit.1,
                    content_modified,
                    has_untracked,
                }))
            }
            _ => Err(malformed("submodule status field", field)),
        }
    }
}

/// 一条 status 记录（porcelain v2 语义的统一模型）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusEntry {
    /// 仓库根相对路径，`/` 分隔；折叠目录带尾部 `/`（与 CLI 输出一致）。
    pub path: String,
    /// rename/copy 的源路径（porcelain v2 type-2 记录的 origPath）。
    pub orig_path: Option<String>,
    /// 暂存区（index）侧状态；无暂存变化为 `None`。
    pub index: Option<StatusState>,
    /// 工作区侧状态；无工作区变化为 `None`。
    pub worktree: Option<StatusState>,
    /// 主分类。
    pub kind: StatusKind,
    /// 子模块状态；`None` 表示非子模块。
    pub submodule: Option<SubmoduleState>,
}

impl StatusEntry {
    fn classify(index: Option<StatusState>, worktree: Option<StatusState>) -> StatusKind {
        let any = |want: StatusState| index == Some(want) || worktree == Some(want);
        if any(StatusState::TypeChanged) {
            StatusKind::TypeChanged
        } else if let Some(i) = index.filter(|s| *s != StatusState::Modified) {
            match i {
                StatusState::Added => StatusKind::Added,
                StatusState::Deleted => StatusKind::Deleted,
                StatusState::Renamed => StatusKind::Renamed,
                StatusState::Copied => StatusKind::Copied,
                StatusState::Unmerged => StatusKind::Unmerged,
                _ => StatusKind::Modified,
            }
        } else if let Some(w) = worktree.filter(|s| *s != StatusState::Modified) {
            match w {
                StatusState::Added => StatusKind::Added,
                StatusState::Deleted => StatusKind::Deleted,
                StatusState::Renamed => StatusKind::Renamed,
                StatusState::Copied => StatusKind::Copied,
                StatusState::Unmerged => StatusKind::Unmerged,
                _ => StatusKind::Modified,
            }
        } else {
            StatusKind::Modified
        }
    }
}

/// status 后端选择（issue #12 配置切换）。
///
/// 默认值为基准胜者 [`StatusImpl::Gix`]（dirty-50k 24,500 条脏区、5 轮
/// release 实测，2027-01，DESKTOP-IBMH65K/win）：gix 94–108ms / 进程内
/// 峰值堆 23.8MiB，CLI 147–168ms / 子进程 commit 峰值 52.0MiB + 进程内
/// 6.9MiB；两实现在全部字段完整性场景（rename、submodule、untracked、
/// unmerged、deleted、intent-to-add）集合逐条一致（差异 0，含 dirty-50k
/// 全量 24,500 条集合比对）。切换入口为
/// [`GitEngine::status_with`](crate::GitEngine::status_with)；需要与系统
/// git（fsmonitor / untracked cache 等仓库本地加速特性）行为完全一致时
/// 选 [`StatusImpl::GitCli`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusImpl {
    /// gix status 平台（进程内，无子进程）。
    #[default]
    Gix,
    /// 系统 git CLI（`git status --porcelain=v2 -z`）。
    GitCli,
}

// ---------------------------------------------------------------------------
// porcelain v2 -z 解析
// ---------------------------------------------------------------------------

fn malformed(what: &str, bytes: &[u8]) -> EngineError {
    EngineError::new(
        EngineErrorKind::InvalidInput,
        "parse porcelain v2",
        format!("bad {what}: {:?}", String::from_utf8_lossy(bytes)),
    )
}

/// 从记录前部按空格切出 `n` 个固定字段，返回其余部分（路径可含空格，
/// 必须整体取到记录尾）。
fn take_fixed_fields(record: &[u8], n: usize) -> EngineResult<(Vec<&[u8]>, &[u8])> {
    let mut rest = record;
    let mut fields = Vec::with_capacity(n);
    for _ in 0..n {
        let idx = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| malformed("fixed field", rest))?;
        fields.push(&rest[..idx]);
        rest = &rest[idx + 1..];
    }
    Ok((fields, rest))
}

fn parse_sub_field(fields: &[&[u8]], at: usize) -> EngineResult<Option<SubmoduleState>> {
    SubmoduleState::parse(
        fields
            .get(at)
            .ok_or_else(|| malformed("missing sub field", b""))?,
    )
}

/// 解析 `git status --porcelain=v2 -z` 的完整输出。
///
/// `#` head 行（仅 `--branch` 下出现）按任务要求跳过；`!` ignored 记录
/// 仅在显式 `--ignored` 下出现，照常解析。未知记录键报
/// [`EngineErrorKind::InvalidInput`]（fail-fast，防静默丢数据）。
pub fn parse_porcelain_v2(raw: &[u8]) -> EngineResult<Vec<StatusEntry>> {
    use StatusState::{Copied, Renamed};

    let mut segments = raw.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut out = Vec::new();
    while let Some(record) = segments.next() {
        let key = record
            .first()
            .ok_or_else(|| malformed("empty record", b""))?;
        let path_of = |bytes: &[u8]| -> String { String::from_utf8_lossy(bytes).into_owned() };
        match key {
            b'1' => {
                let (f, path) = take_fixed_fields(record, 8)?;
                let (index, worktree) = StatusState::parse_xy(f[1])?;
                let submodule = parse_sub_field(&f, 2)?;
                let path = path_of(path);
                out.push(StatusEntry {
                    kind: StatusEntry::classify(index, worktree),
                    index,
                    worktree,
                    submodule,
                    orig_path: None,
                    path,
                });
            }
            b'2' => {
                let (f, path) = take_fixed_fields(record, 9)?;
                let (index, worktree) = StatusState::parse_xy(f[1])?;
                let submodule = parse_sub_field(&f, 2)?;
                let score = f[8];
                // score 形如 `R100` / `C75`：首字母必须与 XY 中的 R/C 一致。
                let kind = match (score.first(), index, worktree) {
                    (Some(b'R'), Some(Renamed), _) | (Some(b'R'), _, Some(Renamed)) => {
                        StatusKind::Renamed
                    }
                    (Some(b'C'), Some(Copied), _) | (Some(b'C'), _, Some(Copied)) => {
                        StatusKind::Copied
                    }
                    _ => return Err(malformed("rename score vs XY", record)),
                };
                // origPath 是紧跟的下一段（type-2 记录后多一个 NUL 分隔段）。
                let orig = segments
                    .next()
                    .ok_or_else(|| malformed("missing origPath", record))?;
                out.push(StatusEntry {
                    kind,
                    index,
                    worktree,
                    submodule,
                    orig_path: Some(path_of(orig)),
                    path: path_of(path),
                });
            }
            b'u' => {
                let (f, path) = take_fixed_fields(record, 10)?;
                let (index, worktree) = StatusState::parse_xy(f[1])?;
                let submodule = parse_sub_field(&f, 2)?;
                let path = path_of(path);
                out.push(StatusEntry {
                    kind: StatusKind::Unmerged,
                    index,
                    worktree,
                    submodule,
                    orig_path: None,
                    path,
                });
            }
            b'?' => {
                if record.len() < 3 || record[1] != b' ' {
                    return Err(malformed("untracked record", record));
                }
                out.push(StatusEntry {
                    kind: StatusKind::Untracked,
                    index: None,
                    worktree: None,
                    submodule: None,
                    orig_path: None,
                    path: path_of(&record[2..]),
                });
            }
            b'!' => {
                if record.len() < 3 || record[1] != b' ' {
                    return Err(malformed("ignored record", record));
                }
                out.push(StatusEntry {
                    kind: StatusKind::Ignored,
                    index: None,
                    worktree: None,
                    submodule: None,
                    orig_path: None,
                    path: path_of(&record[2..]),
                });
            }
            b'#' => {} // head 行（--branch），按 issue #12 忽略。
            _ => return Err(malformed("record key", record)),
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// CLI 实现
// ---------------------------------------------------------------------------

/// `git --exec-path` 直连二进制的解析缓存（Windows 包装进程规避，见
/// [`crate::cat_file`]；解析失败回退 `git` 入口）。
static DIRECT_GIT: OnceLock<std::path::PathBuf> = OnceLock::new();

fn direct_git_binary() -> &'static Path {
    DIRECT_GIT
        .get_or_init(|| {
            #[cfg(windows)]
            {
                crate::proc::resolve_direct_git("git").unwrap_or_else(|| Path::new("git").into())
            }
            #[cfg(not(windows))]
            {
                Path::new("git").to_path_buf()
            }
        })
        .as_path()
}

/// CLI 路径：argv 数组 spawn `git status --porcelain=v2 -z`（零 shell 拼接），
/// 读全 stdout 后解析。
pub(crate) fn status_via_cli(repo_path: &Path) -> EngineResult<Vec<StatusEntry>> {
    let mut cmd = Command::new(direct_git_binary());
    cmd.arg("-C")
        .arg(repo_path)
        // 读路径不写 index/不取可选锁（与引擎只读边界一致）。
        .arg("--no-optional-locks")
        .args(["status", "--porcelain=v2", "-z", "--untracked-files=normal"]);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let out = cmd.output().map_err(|err| {
        EngineError::wrap(EngineErrorKind::ProcessFailed, "spawn git status", err)
    })?;
    if !out.status.success() {
        return Err(EngineError::new(
            EngineErrorKind::ProcessFailed,
            "git status",
            format!(
                "exit {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    parse_porcelain_v2(&out.stdout)
}

// ---------------------------------------------------------------------------
// gix 实现
// ---------------------------------------------------------------------------

/// 两路结果的合并账本：同一 path 可能同时有 index 侧（HEAD 树 vs index）
/// 与 worktree 侧（index vs worktree）变化。
#[derive(Default)]
struct EntrySide {
    index: Option<StatusState>,
    index_orig: Option<String>,
    worktree: Option<StatusState>,
    worktree_orig: Option<String>,
    submodule: Option<SubmoduleState>,
    /// dirwalk 发现的未跟踪条目（porcelain `?`）：无 XY 状态字符。
    untracked: bool,
}

impl EntrySide {
    fn finish(self, path: String, kind: StatusKind) -> StatusEntry {
        StatusEntry {
            kind,
            index: self.index,
            worktree: self.worktree,
            submodule: self.submodule,
            orig_path: self.index_orig.or(self.worktree_orig),
            path,
        }
    }
}

fn submodule_state_from(sm: &gix::submodule::Status) -> SubmoduleState {
    let commit_differs = sm
        .index_id
        .zip(sm.checked_out_head_id)
        .is_some_and(|(index_id, head)| index_id != head);
    let mut state = SubmoduleState {
        commit_differs,
        ..SubmoduleState::default()
    };
    // changes：子模块内部的 status 条目，归纳出内容改动 / 未跟踪内容。
    for item in sm.changes.iter().flatten() {
        match item {
            gix_status::Item::IndexWorktree(index_worktree::Item::Modification {
                status, ..
            }) => {
                if matches!(
                    status,
                    gix_status::plumbing::index_as_worktree::EntryStatus::Change(_)
                        | gix_status::plumbing::index_as_worktree::EntryStatus::Conflict { .. }
                ) {
                    state.content_modified = true;
                }
            }
            gix_status::Item::IndexWorktree(
                index_worktree::Item::DirectoryContents { .. }
                | index_worktree::Item::Rewrite { .. },
            ) => {
                // 未跟踪/重写内容都视为子模块工作区不再干净。
                state.has_untracked = true;
            }
            gix_status::Item::TreeIndex(_) => {
                state.content_modified = true;
            }
        }
    }
    state
}

/// gix 路径：HEAD 树 vs index（tree-index）与 index vs worktree 两路并行，
/// 合并为同一 [`StatusEntry`] 集合。rename 跟踪与 CLI 默认一致：
/// tree-index 走 `status.renames` 配置（默认开），index-worktree 关闭
///（`rewrites=None`，CLI 默认同样不检测未暂存 rename）。
pub(crate) fn status_via_gix(tsr: &ThreadSafeRepository) -> EngineResult<Vec<StatusEntry>> {
    let repo = gix::Repository::from(tsr);
    let platform = repo
        .status(gix::utils::progress::Discard)
        .map_err(|err| EngineError::wrap(EngineErrorKind::WalkStart, "status platform", err))?
        .untracked_files(gix_status::UntrackedFiles::Collapsed)
        .index_worktree_rewrites(None::<gix::diff::Rewrites>)
        .index_worktree_submodules(gix_status::Submodule::AsConfigured { check_dirty: false });
    let iter = platform
        .into_iter(Vec::<gix::bstr::BString>::new())
        .map_err(|err| EngineError::wrap(EngineErrorKind::WalkStart, "status iter", err))?;

    let mut sides: BTreeMap<String, EntrySide> = BTreeMap::new();
    for item in iter {
        let item =
            item.map_err(|err| EngineError::wrap(EngineErrorKind::WalkRead, "status item", err))?;
        match item {
            gix_status::Item::TreeIndex(change) => apply_tree_index_change(&mut sides, change),
            gix_status::Item::IndexWorktree(item) => apply_index_worktree_item(&mut sides, item),
        }
    }

    let mut out = Vec::with_capacity(sides.len());
    for (path, side) in sides {
        let kind = if side.untracked {
            StatusKind::Untracked
        } else {
            match (side.index, side.worktree) {
                (None, None) => {
                    if side.index_orig.is_some() || side.worktree_orig.is_some() {
                        // 仅 rename 双侧无显式状态：按重命名归类。
                        StatusKind::Renamed
                    } else {
                        continue; // 纯 NeedsUpdate 之类：无可见变化，跳过。
                    }
                }
                (index, worktree) => StatusEntry::classify(index, worktree),
            }
        };
        out.push(side.finish(path, kind));
    }
    Ok(out)
}

fn apply_tree_index_change(sides: &mut BTreeMap<String, EntrySide>, change: TreeIndexChange) {
    fn side_of(sides: &mut BTreeMap<String, EntrySide>, p: String) -> &mut EntrySide {
        sides.entry(p).or_default()
    }
    let path = |cow: &std::borrow::Cow<'static, gix::bstr::BStr>| {
        String::from_utf8_lossy(cow).into_owned()
    };
    match change {
        TreeIndexChange::Addition { location, .. } => {
            side_of(sides, path(&location)).index = Some(StatusState::Added);
        }
        TreeIndexChange::Deletion { location, .. } => {
            side_of(sides, path(&location)).index = Some(StatusState::Deleted);
        }
        TreeIndexChange::Modification {
            location,
            previous_entry_mode,
            entry_mode,
            ..
        } => {
            let type_changed =
                previous_entry_mode.to_tree_entry_mode() != entry_mode.to_tree_entry_mode();
            let state = if type_changed {
                StatusState::TypeChanged
            } else {
                StatusState::Modified
            };
            side_of(sides, path(&location)).index.get_or_insert(state);
        }
        TreeIndexChange::Rewrite {
            source_location,
            location,
            copy,
            ..
        } => {
            let side = side_of(sides, path(&location));
            side.index = Some(if copy {
                StatusState::Copied
            } else {
                StatusState::Renamed
            });
            side.index_orig = Some(path(&source_location));
        }
    }
}

fn apply_index_worktree_item(sides: &mut BTreeMap<String, EntrySide>, item: index_worktree::Item) {
    use gix_status::plumbing::index_as_worktree::{Change, EntryStatus};

    match item {
        index_worktree::Item::Modification {
            rela_path, status, ..
        } => {
            let path = String::from_utf8_lossy(&rela_path).into_owned();
            let side = sides.entry(path).or_default();
            match status {
                EntryStatus::Conflict { summary, .. } => {
                    let (index, worktree) = match summary {
                        gix_status::plumbing::index_as_worktree::Conflict::BothDeleted => {
                            (Some(StatusState::Deleted), Some(StatusState::Deleted))
                        }
                        gix_status::plumbing::index_as_worktree::Conflict::AddedByUs => {
                            (Some(StatusState::Added), Some(StatusState::Unmerged))
                        }
                        gix_status::plumbing::index_as_worktree::Conflict::DeletedByThem => {
                            (Some(StatusState::Unmerged), Some(StatusState::Deleted))
                        }
                        gix_status::plumbing::index_as_worktree::Conflict::AddedByThem => {
                            (Some(StatusState::Unmerged), Some(StatusState::Added))
                        }
                        gix_status::plumbing::index_as_worktree::Conflict::DeletedByUs => {
                            (Some(StatusState::Deleted), Some(StatusState::Unmerged))
                        }
                        gix_status::plumbing::index_as_worktree::Conflict::BothAdded => {
                            (Some(StatusState::Added), Some(StatusState::Added))
                        }
                        gix_status::plumbing::index_as_worktree::Conflict::BothModified => {
                            (Some(StatusState::Unmerged), Some(StatusState::Unmerged))
                        }
                    };
                    side.index = index;
                    side.worktree = worktree;
                }
                EntryStatus::Change(change) => match change {
                    Change::Removed => side.worktree = Some(StatusState::Deleted),
                    Change::Type { .. } => side.worktree = Some(StatusState::TypeChanged),
                    Change::Modification { .. } => side.worktree = Some(StatusState::Modified),
                    Change::SubmoduleModification(sm) => {
                        side.worktree = Some(StatusState::Modified);
                        side.submodule = Some(submodule_state_from(&sm));
                    }
                },
                // 仅 stat 刷新提示，porcelain 无对应记录，跳过。
                EntryStatus::NeedsUpdate(_) => {}
                // `git add -N`：porcelain 实测为 `.A`（worktree 位 A）。
                EntryStatus::IntentToAdd => side.worktree = Some(StatusState::Added),
            }
        }
        index_worktree::Item::DirectoryContents { entry, .. } => {
            if !matches!(entry.status, gix::dir::entry::Status::Untracked) {
                return; // Ignored / Pruned：默认不透出（与 CLI 默认一致）。
            }
            let mut path = String::from_utf8_lossy(&entry.rela_path).into_owned();
            if entry
                .disk_kind
                .is_some_and(|k| matches!(k, gix::dir::entry::Kind::Directory))
                && !path.ends_with('/')
            {
                path.push('/'); // 折叠目录与 CLI 的 `? dir/` 形态对齐。
            }
            let side = sides.entry(path).or_default();
            side.untracked = true;
        }
        index_worktree::Item::Rewrite {
            source,
            dirwalk_entry,
            copy,
            ..
        } => {
            let path = String::from_utf8_lossy(&dirwalk_entry.rela_path).into_owned();
            let side = sides.entry(path).or_default();
            side.worktree = Some(if copy {
                StatusState::Copied
            } else {
                StatusState::Renamed
            });
            side.worktree_orig = Some(String::from_utf8_lossy(source.rela_path()).into_owned());
        }
    }
}

// ---------------------------------------------------------------------------
// 集合比对（基准 / 校验用）
// ---------------------------------------------------------------------------

/// 两套实现输出集合的比对结果（按 path 对齐，字段级比较）。
#[derive(Debug, Default, Clone)]
pub struct StatusDiff {
    /// 仅在 `a` 中出现（或字段不同，此处为 `a` 版本）的条目。
    pub only_in_a: Vec<StatusEntry>,
    /// 仅在 `b` 中出现（或字段不同，此处为 `b` 版本）的条目。
    pub only_in_b: Vec<StatusEntry>,
    /// 完全一致的条目数。
    pub identical: usize,
}

impl StatusDiff {
    pub fn is_empty(&self) -> bool {
        self.only_in_a.is_empty() && self.only_in_b.is_empty()
    }
}

/// 按集合语义比对两份 status 输出（键 = path；同键字段不同记双侧）。
pub fn compare_status_sets(a: &[StatusEntry], b: &[StatusEntry]) -> StatusDiff {
    let mut map_b: BTreeMap<&str, &StatusEntry> = b.iter().map(|e| (e.path.as_str(), e)).collect();
    let mut diff = StatusDiff::default();
    for entry in a {
        match map_b.remove(entry.path.as_str()) {
            Some(other) if other == entry => diff.identical += 1,
            Some(_) => {
                diff.only_in_a.push(entry.clone());
                diff.only_in_b.push(entry.clone());
            }
            None => diff.only_in_a.push(entry.clone()),
        }
    }
    diff.only_in_b.extend(map_b.into_values().cloned());
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 实测字节（git 2.55.windows.3，probe v4 场景仓）：
    /// staged M/A/D + unstaged M/D + staged rename(type-2) + untracked
    /// （含折叠目录、空格路径、中文路径）。
    const RAW_SCENARIOS: &[u8] = concat!(
        "1 M. N... 100644 100644 100644 9b92440bef57db923d9c4e550236e649c76b4171 ",
        "57f1e4b1bbfa3bd6a84b8f8bd4689af7096f781e base.txt\0",
        "1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 ",
        "ff82e3a91d234bf6457577b61c7bae9773ba2d39 copy-dst.txt\0",
        "1 D. N... 100644 000000 000000 4dad455a5e05e024236bfc82dfad8e8c054bb241 ",
        "0000000000000000000000000000000000000000 kill.txt\0",
        "1 .M N... 100644 100644 100644 162368ea700c1f70a97b457cdb9f8536c2557a40 ",
        "162368ea700c1f70a97b457cdb9f8536c2557a40 mod.txt\0",
        "2 R. N... 100644 100644 100644 80c508ae90f0baa3c704efcd815b14252c8a3c6c ",
        "80c508ae90f0baa3c704efcd815b14252c8a3c6c R100 ren-new.txt\0ren-old.txt\0",
        "1 .D N... 100644 100644 000000 651fd526894e7e02cd39faaf2e5fe7e5b65379c8 ",
        "651fd526894e7e02cd39faaf2e5fe7e5b65379c8 sub/deep.txt\0",
        "? .gitignore\0? newdir/\0? untracked file.txt\0? 中文-未跟踪.txt\0",
    )
    .as_bytes();

    /// 实测字节：intent-to-add（`.A` + 全零哈希）与子模块 `S.M.`。
    const RAW_SUBMODULE_ITA: &[u8] = concat!(
        "1 .A N... 000000 000000 100644 0000000000000000000000000000000000000000 ",
        "0000000000000000000000000000000000000000 ita.txt\0",
        "1 .M S.M. 160000 160000 160000 5dd2d9cf78796d58cf1ae2065dcca969dc0f7f26 ",
        "5dd2d9cf78796d58cf1ae2065dcca969dc0f7f26 mysub\0",
        "1 .M SC.. 160000 160000 160000 5dd2d9cf78796d58cf1ae2065dcca969dc0f7f26 ",
        "5dd2d9cf78796d58cf1ae2065dcca969dc0f7f26 mysub2\0",
    )
    .as_bytes();

    /// 实测字节：合并冲突 `u UU`（4 mode + 3 hash）。
    const RAW_UNMERGED: &[u8] =
        "u UU N... 100644 100644 100644 100644 a71761eb41c18d34d8ff7190c7d7f82912f24ac2 \
         35eb0a81bfc039336803f4e6d6d0c77221a01c20 a5003a2d772c1ca271235af3988b67bc21eb8d74 c.txt\0"
            .as_bytes();

    fn entry(path: &str) -> StatusEntry {
        let mut all = parse_porcelain_v2(RAW_SCENARIOS).expect("parse");
        all.retain(|e| e.path == path);
        assert_eq!(all.len(), 1, "exactly one entry for {path}");
        all.pop().expect("checked")
    }

    #[test]
    fn porcelain_v2_changed_entries() {
        let entries = parse_porcelain_v2(RAW_SCENARIOS).expect("parse");
        assert_eq!(entries.len(), 10);

        let staged_mod = entry("base.txt");
        assert_eq!(staged_mod.index, Some(StatusState::Modified));
        assert_eq!(staged_mod.worktree, None);
        assert_eq!(staged_mod.kind, StatusKind::Modified);

        let staged_add = entry("copy-dst.txt");
        assert_eq!(staged_add.index, Some(StatusState::Added));
        assert_eq!(staged_add.kind, StatusKind::Added);

        let staged_del = entry("kill.txt");
        assert_eq!(staged_del.index, Some(StatusState::Deleted));
        assert_eq!(staged_del.kind, StatusKind::Deleted);

        let wt_mod = entry("mod.txt");
        assert_eq!(wt_mod.index, None);
        assert_eq!(wt_mod.worktree, Some(StatusState::Modified));

        let wt_del = entry("sub/deep.txt");
        assert_eq!(wt_del.worktree, Some(StatusState::Deleted));

        let rename = entry("ren-new.txt");
        assert_eq!(rename.index, Some(StatusState::Renamed));
        assert_eq!(rename.worktree, None);
        assert_eq!(rename.kind, StatusKind::Renamed);
        assert_eq!(rename.orig_path.as_deref(), Some("ren-old.txt"));
    }

    #[test]
    fn porcelain_v2_untracked_paths_with_spaces_and_cjk() {
        assert_eq!(entry("untracked file.txt").kind, StatusKind::Untracked);
        assert_eq!(entry("中文-未跟踪.txt").kind, StatusKind::Untracked);
        assert_eq!(entry("newdir/").kind, StatusKind::Untracked);
    }

    #[test]
    fn porcelain_v2_intent_to_add_and_submodule_fields() {
        let entries = parse_porcelain_v2(RAW_SUBMODULE_ITA).expect("parse");
        assert_eq!(entries.len(), 3);

        let ita = &entries[0];
        assert_eq!(ita.path, "ita.txt");
        assert_eq!(ita.index, None);
        assert_eq!(ita.worktree, Some(StatusState::Added));
        assert_eq!(ita.kind, StatusKind::Added);

        let dirty = &entries[1];
        assert_eq!(
            dirty.submodule,
            Some(SubmoduleState {
                content_modified: true,
                ..Default::default()
            })
        );

        let commit_differs = &entries[2];
        assert_eq!(
            commit_differs.submodule,
            Some(SubmoduleState {
                commit_differs: true,
                ..Default::default()
            })
        );
    }

    #[test]
    fn porcelain_v2_unmerged_record() {
        let entries = parse_porcelain_v2(RAW_UNMERGED).expect("parse");
        assert_eq!(entries.len(), 1);
        let c = &entries[0];
        assert_eq!(c.path, "c.txt");
        assert_eq!(c.kind, StatusKind::Unmerged);
        assert_eq!(c.index, Some(StatusState::Unmerged));
        assert_eq!(c.worktree, Some(StatusState::Unmerged));
    }

    #[test]
    fn porcelain_v2_head_records_and_ignored() {
        // `#` head 行（仅 --branch 下出现）应被跳过。
        let raw =
            b"# branch.oid 85118c98b0ee253deae8bf855b6e2c171a9f0cd3\0# branch.head main\0? x.txt\0";
        let entries = parse_porcelain_v2(raw).expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "x.txt");

        // `!` ignored 记录（--ignored 下出现）解析为 Ignored。
        let raw = b"! build/\0";
        let entries = parse_porcelain_v2(raw).expect("parse");
        assert_eq!(entries[0].kind, StatusKind::Ignored);
        assert_eq!(entries[0].path, "build/");
    }

    #[test]
    fn porcelain_v2_malformed_rejected() {
        // 未知记录键 fail-fast。
        assert_eq!(
            parse_porcelain_v2(b"9 N... x\0").unwrap_err().kind,
            EngineErrorKind::InvalidInput
        );
        // type-2 记录缺 origPath。
        assert_eq!(
            parse_porcelain_v2(b"2 R. N... 100644 100644 100644 1 2 R100 p.txt\0")
                .unwrap_err()
                .kind,
            EngineErrorKind::InvalidInput
        );
    }

    #[test]
    fn compare_sets_reports_field_diffs() {
        let a = parse_porcelain_v2(RAW_SCENARIOS).expect("parse a");
        let mut b = parse_porcelain_v2(RAW_SCENARIOS).expect("parse b");
        b.retain(|e| e.path != "kill.txt");
        let diff = compare_status_sets(&a, &b);
        assert_eq!(diff.identical, 9);
        assert_eq!(diff.only_in_a.len(), 1);
        assert!(diff.only_in_a.iter().all(|e| e.path == "kill.txt"));
        assert!(diff.only_in_b.is_empty());
        assert!(!diff.is_empty());

        let diff = compare_status_sets(&a, &a);
        assert!(diff.is_empty());
        assert_eq!(diff.identical, 10);
    }
}
