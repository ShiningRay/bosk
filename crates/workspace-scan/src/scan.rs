//! 并行目录扫描器：仓库根停止下探、剪枝、深度上限、环防护与结果归组。

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::Condvar;
use std::time::Instant;

use crate::config::ScanConfig;
use crate::detect::{GitFileKind, is_bare_head, parse_gitdir_contents};
use crate::error::{ScanError, ScanResult};
use crate::glob::GlobMatcher;
use crate::identity::Visited;
use crate::model::{
    DiscoveredRepo, IncrementalScan, RepoChange, RepoGroup, RepoKind, ScanDiff, ScanReport,
    ScanStats,
};
use crate::path_util::{normalize_path, path_key};

pub struct WorkspaceScanner {
    config: ScanConfig,
    matcher: GlobMatcher,
}

impl WorkspaceScanner {
    pub fn new(config: ScanConfig) -> Self {
        let matcher = GlobMatcher::new(&config.prune_dirs, &config.custom_prune_globs);
        Self { config, matcher }
    }

    pub fn config(&self) -> &ScanConfig {
        &self.config
    }

    pub fn scan(&self, root: &Path) -> ScanResult<ScanReport> {
        let absolute = std::path::absolute(root).map_err(|source| ScanError::Io {
            path: root.to_path_buf(),
            source,
        })?;
        let root = normalize_path(&absolute);
        match fs::metadata(&root) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Err(ScanError::RootNotDirectory(root)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Err(ScanError::RootNotFound(root));
            }
            Err(source) => {
                return Err(ScanError::Io {
                    path: root,
                    source,
                });
            }
        }
        let started = Instant::now();
        let (visited, root_token) = match Visited::new(&root) {
            Ok(pair) => pair,
            Err(source) => {
                return Err(ScanError::Io {
                    path: root.clone(),
                    source,
                });
            }
        };
        let queue = WorkQueue::new(Job {
            path: root.clone(),
            depth: 0,
            parent_real: root_token.job_real_path().to_path_buf(),
        });
        let shared = Shared {
            root: root.clone(),
            queue,
            collector: Mutex::new(Collector::default()),
            visited: Mutex::new(visited),
        };
        let workers = self.config.effective_concurrency();
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| self.worker_loop(&shared));
            }
        });

        let mut collector = shared
            .collector
            .into_inner()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut repos = std::mem::take(&mut collector.repos);
        repos.sort_by_key(|repo| path_key(&repo.path));
        repos.dedup_by(|a, b| path_key(&a.path) == path_key(&b.path));
        let mut groups: Vec<RepoGroup> = collector
            .groups
            .into_values()
            .map(|mut group| {
                group.worktrees.sort_by_key(|path| path_key(path));
                group.worktrees.dedup_by(|a, b| path_key(a) == path_key(b));
                group.submodules.sort_by_key(|path| path_key(path));
                group.submodules.dedup_by(|a, b| path_key(a) == path_key(b));
                RepoGroup {
                    main: group.main,
                    worktrees: group.worktrees,
                    submodules: group.submodules,
                }
            })
            .collect();
        groups.sort_by_key(|group| path_key(&group.main));
        let mut stats = collector.stats;
        stats.elapsed = started.elapsed();
        Ok(ScanReport {
            root,
            repos,
            groups,
            stats,
        })
    }

    /// 增量重扫入口：重新扫描后与上一份报告做仓库级 diff。
    /// 外部文件监听器（notify / crates/watcher）在防抖到期后调用即可。
    pub fn rescan(&self, root: &Path, previous: &ScanReport) -> ScanResult<IncrementalScan> {
        let report = self.scan(root)?;
        let diff = diff_reports(previous, &report);
        Ok(IncrementalScan { report, diff })
    }

    fn worker_loop(&self, shared: &Shared) {
        while let Some(job) = shared.queue.next() {
            let outcome = self.process_dir(job, shared);
            {
                let mut collector = shared
                    .collector
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                collector.stats.dirs_scanned += outcome.dirs_scanned;
                collector.stats.dirs_pruned += outcome.dirs_pruned;
                collector.stats.dirs_depth_skipped += outcome.dirs_depth_skipped;
                collector.stats.symlink_cycles_skipped += outcome.symlink_cycles_skipped;
                collector.stats.bare_skipped += outcome.bare_skipped;
                collector.stats.malformed_git_files += outcome.malformed_git_files;
                collector.stats.io_errors += outcome.io_errors;
                for repo in outcome.repos {
                    collector.add_repo(repo);
                }
                for pending in outcome.submodules {
                    collector.add_submodule(&pending.main, &pending.path);
                }
            }
            shared.queue.push_many(outcome.children);
            shared.queue.finish();
        }
    }

    fn process_dir(&self, job: Job, shared: &Shared) -> DirOutcome {
        let mut outcome = DirOutcome {
            dirs_scanned: 1,
            ..DirOutcome::default()
        };
        let dir = &job.path;
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(_) => {
                outcome.io_errors += 1;
                return outcome;
            }
        };
        let mut has_head = false;
        let mut has_objects = false;
        let mut has_refs = false;
        let mut children_raw: Vec<(PathBuf, OsString, bool)> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => {
                    outcome.io_errors += 1;
                    continue;
                }
            };
            let name = entry.file_name();
            let child_path = entry.path();
            let file_type = match entry.file_type() {
                Ok(file_type) => file_type,
                Err(_) => {
                    outcome.io_errors += 1;
                    continue;
                }
            };
            if name == ".git" {
                match inspect_dot_git(dir) {
                    DotGit::Repo => {
                        outcome.repos.push(make_repo(
                            shared.root_ref(),
                            dir,
                            RepoKind::Repo,
                            None,
                            None,
                            false,
                        ));
                        return outcome;
                    }
                    DotGit::Worktree(main) => {
                        outcome.repos.push(make_repo(
                            shared.root_ref(),
                            dir,
                            RepoKind::Worktree,
                            Some(main),
                            None,
                            false,
                        ));
                        return outcome;
                    }
                    DotGit::Submodule(main) => {
                        outcome.submodules.push(PendingSubmodule {
                            main,
                            path: dir.clone(),
                        });
                        return outcome;
                    }
                    DotGit::Other(gitdir) => {
                        outcome.repos.push(make_repo(
                            shared.root_ref(),
                            dir,
                            RepoKind::Repo,
                            None,
                            Some(gitdir),
                            false,
                        ));
                        return outcome;
                    }
                    DotGit::Malformed => {
                        outcome.malformed_git_files += 1;
                        continue;
                    }
                    DotGit::Ignored => continue,
                }
            }
            if name == "HEAD" && file_type.is_file() {
                has_head = true;
            } else if name == "objects" && file_type.is_dir() {
                has_objects = true;
            } else if name == "refs" && file_type.is_dir() {
                has_refs = true;
            }
            if file_type.is_dir() || file_type.is_symlink() {
                children_raw.push((child_path, name, file_type.is_symlink()));
            }
        }

        if has_head && has_objects && has_refs && is_bare_head(&dir.join("HEAD")) {
            if self.config.include_bare {
                outcome.repos.push(make_repo(
                    shared.root_ref(),
                    dir,
                    RepoKind::Repo,
                    None,
                    None,
                    true,
                ));
            } else {
                outcome.bare_skipped += 1;
            }
            return outcome;
        }

        let parent_real = job.parent_real.as_path();
        for (child_path, name, is_link) in children_raw {
            let rel = child_path
                .strip_prefix(shared.root_ref())
                .unwrap_or(&child_path)
                .to_string_lossy()
                .replace('\\', "/");
            let name_text = name.to_string_lossy();
            if self.matcher.is_pruned(&rel, &name_text) {
                outcome.dirs_pruned += 1;
                continue;
            }
            let child_depth = job.depth + 1;
            if let Some(max_depth) = self.config.max_depth
                && child_depth > max_depth
            {
                outcome.dirs_depth_skipped += 1;
                continue;
            }
            // Windows 普通目录由 `file_type().is_dir()` 已知是目录，无需额外 stat；
            // 只有符号链接/junction 需要跟随元数据（Unix 还需 metadata 的 dev/ino）。
            let meta = if cfg!(windows) && !is_link {
                None
            } else {
                match fs::metadata(&child_path) {
                    Ok(meta) if meta.is_dir() => Some(meta),
                    Ok(_) => continue,
                    Err(_) => {
                        outcome.io_errors += 1;
                        continue;
                    }
                }
            };
            let claim = {
                let mut visited = shared
                    .visited
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                visited.try_claim_child(&child_path, parent_real, &name, meta.as_ref(), is_link)
            };
            match claim {
                Ok(Some(token)) => {
                    outcome.children.push(Job {
                        path: child_path,
                        depth: child_depth,
                        parent_real: token.real_path(),
                    });
                }
                Ok(None) => {
                    outcome.symlink_cycles_skipped += 1;
                }
                Err(_) => {
                    outcome.io_errors += 1;
                }
            }
        }
        outcome
    }
}

fn make_repo(
    root: &Path,
    dir: &Path,
    kind: RepoKind,
    worktree_of: Option<PathBuf>,
    gitdir: Option<PathBuf>,
    is_bare: bool,
) -> DiscoveredRepo {
    let rel_path = dir.strip_prefix(root).unwrap_or(dir).to_path_buf();
    let name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.to_string_lossy().into_owned());
    DiscoveredRepo {
        path: dir.to_path_buf(),
        rel_path,
        kind,
        worktree_of,
        name,
        gitdir,
        is_bare,
    }
}

enum DotGit {
    Repo,
    Worktree(PathBuf),
    Submodule(PathBuf),
    Other(PathBuf),
    Malformed,
    Ignored,
}

fn inspect_dot_git(dir: &Path) -> DotGit {
    let path = dir.join(".git");
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(_) => return DotGit::Ignored,
    };
    if meta.is_dir() {
        return DotGit::Repo;
    }
    if !meta.is_file() {
        return DotGit::Ignored;
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => return DotGit::Malformed,
    };
    let contents = String::from_utf8_lossy(&bytes);
    match parse_gitdir_contents(dir, &contents) {
        Ok(GitFileKind::Worktree { main }) => DotGit::Worktree(main),
        Ok(GitFileKind::Submodule { main }) => DotGit::Submodule(main),
        Ok(GitFileKind::Other { gitdir }) => DotGit::Other(gitdir),
        Err(_) => DotGit::Malformed,
    }
}

fn diff_reports(before: &ScanReport, after: &ScanReport) -> ScanDiff {
    let before_map: HashMap<String, &DiscoveredRepo> = before
        .repos
        .iter()
        .map(|repo| (path_key(&repo.path), repo))
        .collect();
    let after_map: HashMap<String, &DiscoveredRepo> = after
        .repos
        .iter()
        .map(|repo| (path_key(&repo.path), repo))
        .collect();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for repo in &after.repos {
        match before_map.get(&path_key(&repo.path)) {
            None => added.push(repo.clone()),
            Some(old) if *old != repo => changed.push(RepoChange {
                before: (*old).clone(),
                after: repo.clone(),
            }),
            Some(_) => {}
        }
    }
    let mut removed = Vec::new();
    for repo in &before.repos {
        if !after_map.contains_key(&path_key(&repo.path)) {
            removed.push(repo.clone());
        }
    }
    added.sort_by_key(|repo| path_key(&repo.path));
    removed.sort_by_key(|repo| path_key(&repo.path));
    changed.sort_by_key(|change| path_key(&change.after.path));
    ScanDiff {
        added,
        removed,
        changed,
        groups_changed: before.groups != after.groups,
    }
}

struct Job {
    path: PathBuf,
    depth: usize,
    parent_real: PathBuf,
}

#[derive(Default)]
struct DirOutcome {
    dirs_scanned: u64,
    dirs_pruned: u64,
    dirs_depth_skipped: u64,
    symlink_cycles_skipped: u64,
    bare_skipped: u64,
    malformed_git_files: u64,
    io_errors: u64,
    repos: Vec<DiscoveredRepo>,
    submodules: Vec<PendingSubmodule>,
    children: Vec<Job>,
}

struct PendingSubmodule {
    main: PathBuf,
    path: PathBuf,
}

struct GroupAccum {
    main: PathBuf,
    worktrees: Vec<PathBuf>,
    submodules: Vec<PathBuf>,
}

#[derive(Default)]
struct Collector {
    repos: Vec<DiscoveredRepo>,
    groups: HashMap<String, GroupAccum>,
    stats: ScanStats,
}

impl Collector {
    fn add_repo(&mut self, repo: DiscoveredRepo) {
        match repo.kind {
            RepoKind::Repo => {
                let key = path_key(&repo.path);
                self.groups
                    .entry(key)
                    .or_insert_with(|| GroupAccum {
                        main: repo.path.clone(),
                        worktrees: Vec::new(),
                        submodules: Vec::new(),
                    })
                    .main = repo.path.clone();
            }
            RepoKind::Worktree => {
                if let Some(main) = &repo.worktree_of {
                    let group = self
                        .groups
                        .entry(path_key(main))
                        .or_insert_with(|| GroupAccum {
                            main: main.clone(),
                            worktrees: Vec::new(),
                            submodules: Vec::new(),
                        });
                    group.worktrees.push(repo.path.clone());
                }
            }
            RepoKind::Submodule => {
                if let Some(main) = &repo.worktree_of {
                    self.add_submodule(main, &repo.path);
                }
            }
        }
        self.repos.push(repo);
    }

    fn add_submodule(&mut self, main: &Path, path: &Path) {
        let group = self
            .groups
            .entry(path_key(main))
            .or_insert_with(|| GroupAccum {
                main: main.to_path_buf(),
                worktrees: Vec::new(),
                submodules: Vec::new(),
            });
        group.submodules.push(path.to_path_buf());
    }
}

struct QueueState {
    jobs: VecDeque<Job>,
    in_flight: usize,
}

struct WorkQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

impl WorkQueue {
    fn new(root_job: Job) -> Self {
        let mut jobs = VecDeque::new();
        jobs.push_back(root_job);
        Self {
            state: Mutex::new(QueueState { jobs, in_flight: 0 }),
            ready: Condvar::new(),
        }
    }

    fn next(&self) -> Option<Job> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(job) = state.jobs.pop_front() {
                state.in_flight += 1;
                return Some(job);
            }
            if state.in_flight == 0 {
                self.ready.notify_all();
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn push_many(&self, jobs: Vec<Job>) {
        if jobs.is_empty() {
            return;
        }
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.jobs.extend(jobs);
        drop(state);
        self.ready.notify_all();
    }

    fn finish(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if state.in_flight == 0 && state.jobs.is_empty() {
            self.ready.notify_all();
        }
    }
}

struct Shared {
    root: PathBuf,
    queue: WorkQueue,
    collector: Mutex<Collector>,
    visited: Mutex<Visited>,
}

impl Shared {
    fn root_ref(&self) -> &Path {
        &self.root
    }
}
