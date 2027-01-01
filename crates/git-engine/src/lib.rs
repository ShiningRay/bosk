//! git-engine：Git 读路径引擎（docs/plan.md §6.2「批量读历史」、§6.3 异步纪律）。
//!
//! 用 [`gix`]（gitoxide 0.91.0，精确锁定）直读 refs 与 commit 对象，在后台
//! 线程按 `--date-order` 语义流式遍历 HEAD 可达历史的前 N 条（默认
//! 10,000，可配），按块（每 [`CHUNK_SIZE`] 条）经 std mpsc channel 推给
//! UI，UI 线程零阻塞。walk 全程在后台线程，分块间 UI 自主轮询聚合，
//! 每次聚合只 notify 一次（§6.3「严禁每行 notify」由 ui-graph 落实）。
//!
//! 排序选型（2027-01 实测定案）：gix 的 `Sorting::TopoOrder`/`DateOrder`
//!（等价 `git log --topo-order/--date-order`）在首次产出前需要探索全部可
//! 见历史，1M 级仓库首屏会整段阻塞；故默认用 `Sorting::ByCommitTime`
//! 流式优先队列——提交时间单调递增的仓库（含 bench-gen 夹具与绝大多数
//! 真实仓库）下其输出满足「子先父后」，与 `git rev-list --date-order`
//! 一致（校验见 [`verify`] 与集成测试）。时钟倒流的仓库可能出孤泳道，
//! 属已知取舍，后续切片再补拓扑快照方案（plan §6.3 跳转恢复机制）。

use std::collections::HashMap;
use std::fmt;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::thread;
use std::time::Instant;

use gix::bstr::ByteSlice;
use gix::hash::ObjectId;
use gix::refs::TargetRef;
use gix::revision::walk::{CommitTimeOrder, Sorting};

/// 默认读取条数（docs/plan.md §7 Phase 0 Day 3–5 切片指标）。
pub const DEFAULT_MAX_COUNT: usize = 10_000;
/// 每批发给 UI 的提交数：约 16ms 一批（§6.3 chunk 纪律）。
pub const CHUNK_SIZE: usize = 500;

/// 引擎错误：保留上下文说明与底层错误串，不引入额外错误库依赖。
#[derive(Debug, Clone)]
pub struct EngineError {
    pub context: &'static str,
    pub message: String,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "git-engine {}: {}", self.context, self.message)
    }
}

impl std::error::Error for EngineError {}

/// ref 装饰类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Branch,
    Tag,
}

/// 分支/标签装饰（commit 列表行内显示与跳转入口）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefDecoration {
    /// 短名：`main`、`feat-0`、`v1.0`。
    pub name: String,
    pub kind: RefKind,
    /// 该 ref 是否是当前 HEAD 的引用分支。
    pub is_head: bool,
}

/// 一行提交（列表行 + 泳道布局的输入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitRow {
    /// 40 位 hex 提交 id。
    pub oid: String,
    /// 父提交 40 位 hex（按 git 的第一父在前顺序）。
    pub parents: Vec<String>,
    pub author: String,
    /// committer 时间（unix 秒；walk 排序键）。
    pub commit_time: i64,
    /// message 首行（summary）。
    pub subject: String,
    pub refs: Vec<RefDecoration>,
}

/// 流事件：批量数据 / 完成 / 失败。
#[derive(Debug)]
pub enum StreamEvent {
    /// [`start_index`] 起的连续 [`rows`]（按行序）。
    Batch {
        start_index: usize,
        rows: Vec<CommitRow>,
    },
    /// 全部读取完成（engine 侧总耗时，供埋点）。
    Done {
        total: usize,
        elapsed_ms: u128,
    },
    Error(String),
}

/// 流式读取配置。
#[derive(Debug, Clone)]
pub struct ReaderConfig {
    pub repo_path: PathBuf,
    pub max_count: usize,
    pub chunk_size: usize,
}

impl ReaderConfig {
    pub fn new(repo_path: impl Into<PathBuf>) -> Self {
        Self {
            repo_path: repo_path.into(),
            max_count: DEFAULT_MAX_COUNT,
            chunk_size: CHUNK_SIZE,
        }
    }
}

/// 在新的 OS 线程上启动流式读取，立即返回事件接收端。
///
/// UI 侧用 [`drain_available`] 在自己的帧循环/定时轮询里非阻塞聚合；
/// 每聚合一批只请求一次重绘。
pub fn spawn_stream_reader(cfg: ReaderConfig) -> Receiver<StreamEvent> {
    let (tx, rx) = channel();
    thread::Builder::new()
        .name("git-engine-reader".into())
        .spawn(move || run_reader(&cfg, &tx))
        .expect("spawn git-engine reader thread");
    rx
}

fn run_reader(cfg: &ReaderConfig, tx: &std::sync::mpsc::Sender<StreamEvent>) {
    if let Err(err) = try_run_reader(cfg, tx) {
        let _ = tx.send(StreamEvent::Error(err.to_string()));
    }
}

fn try_run_reader(
    cfg: &ReaderConfig,
    tx: &std::sync::mpsc::Sender<StreamEvent>,
) -> Result<(), EngineError> {
    let started = Instant::now();
    fn e(context: &'static str, err: impl fmt::Display) -> EngineError {
        EngineError {
            context,
            message: err.to_string(),
        }
    }

    let mut repo = gix::discover(&cfg.repo_path)
        .map_err(|err| e("discover repo", err))?;
    // ByCommitTime 排序下每个提交会在入队（取时间）与出队（取元数据）各读
    // 一次对象，缓存把重复解压挡掉（gix 文档建议）。
    repo.object_cache_size_if_unset(32 * 1024 * 1024);

    let mut head = repo.head().map_err(|err| e("read HEAD", err))?;
    let head_commit = head
        .peel_to_commit()
        .map_err(|err| e("peel HEAD to commit", err))?;
    let head_id = head_commit.id;
    let head_ref_name: Option<String> = head
        .referent_name()
        .map(|name| name.as_bstr().to_str_lossy().into_owned());

    // refs 装饰：refs/heads/* 与 refs/tags/*，符号 ref（如 HEAD）跳过。
    let mut decorations: HashMap<ObjectId, Vec<RefDecoration>> = HashMap::new();
    for reference in repo
        .references()
        .map_err(|err| e("open references", err))?
        .all()
        .map_err(|err| e("iterate references", err))?
    {
        let reference = reference.map_err(|err| e("read reference", err))?;
        let name = reference.name();
        let full_bytes = name.as_bstr().as_bytes();
        let (kind, short) = if let Some(rest) = full_bytes.strip_prefix(b"refs/heads/") {
            (RefKind::Branch, rest)
        } else if let Some(rest) = full_bytes.strip_prefix(b"refs/tags/") {
            (RefKind::Tag, rest)
        } else {
            continue;
        };
        let TargetRef::Object(id) = reference.target() else {
            continue; // 符号引用（HEAD 等）不作为装饰。
        };
        let is_head = head_ref_name
            .as_deref()
            .is_some_and(|h| h.as_bytes() == full_bytes);
        decorations.entry(id.into()).or_default().push(RefDecoration {
            name: short.to_str_lossy().into_owned(),
            kind,
            is_head,
        });
    }

    let walk = repo
        .rev_walk([head_id])
        .sorting(Sorting::ByCommitTime(CommitTimeOrder::NewestFirst))
        .all()
        .map_err(|err| e("start revision walk", err))?;

    let mut sent = 0usize;
    let mut batch: Vec<CommitRow> = Vec::with_capacity(cfg.chunk_size);
    for info in walk {
        if sent >= cfg.max_count {
            break;
        }
        let info = info.map_err(|err| e("walk commit", err))?;
        let commit = info
            .object()
            .map_err(|err| e("load commit object", err))?;
        let subject = String::from_utf8_lossy(
            commit
                .message()
                .map_err(|err| e("read message", err))?
                .summary()
                .as_bytes(),
        )
        .into_owned();
        let author = commit
            .author()
            .map_err(|err| e("read author", err))?
            .name
            .to_str_lossy()
            .into_owned();
        let commit_time = info.commit_time.unwrap_or_default();
        let mut refs = decorations.remove(&info.id).unwrap_or_default();
        if info.id == head_id && refs.is_empty() {
            // 分离 HEAD：给行内一个可跳转的标记。
            refs.push(RefDecoration {
                name: "HEAD".into(),
                kind: RefKind::Branch,
                is_head: true,
            });
        }
        let row = CommitRow {
            oid: info.id.to_string(),
            parents: info
                .parent_ids
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<String>>(),
            author,
            commit_time,
            subject,
            refs,
        };
        batch.push(row);
        sent += 1;
        if batch.len() >= cfg.chunk_size {
            let rows = std::mem::take(&mut batch);
            tx.send(StreamEvent::Batch {
                start_index: sent - rows.len(),
                rows,
            })
            .map_err(|err| e("send batch", err))?;
            batch = Vec::with_capacity(cfg.chunk_size);
        }
    }
    if !batch.is_empty() {
        tx.send(StreamEvent::Batch {
            start_index: sent - batch.len(),
            rows: batch,
        })
        .map_err(|err| e("send tail batch", err))?;
    }
    tx.send(StreamEvent::Done {
        total: sent,
        elapsed_ms: started.elapsed().as_millis(),
    })
    .map_err(|err| e("send done", err))?;
    Ok(())
}

/// 聚合泵回调收到的事件。
#[derive(Debug)]
pub enum DrainEvent {
    Batch {
        start_index: usize,
        rows: Vec<CommitRow>,
    },
    Done {
        total: usize,
        elapsed_ms: u128,
    },
}

/// 非阻塞取走当前可用的事件（UI 每次唤醒调用）。
pub fn drain_available(
    rx: &Receiver<StreamEvent>,
    mut on_event: impl FnMut(DrainEvent),
) -> DrainOutcome {
    loop {
        match rx.try_recv() {
            Ok(StreamEvent::Batch { start_index, rows }) => {
                on_event(DrainEvent::Batch { start_index, rows })
            }
            Ok(StreamEvent::Done { total, elapsed_ms }) => {
                on_event(DrainEvent::Done { total, elapsed_ms });
                return DrainOutcome::Finished;
            }
            Err(TryRecvError::Disconnected) => return DrainOutcome::Finished,
            Err(TryRecvError::Empty) => return DrainOutcome::Pending,
            Ok(StreamEvent::Error(msg)) => {
                on_batch_error(&msg);
                return DrainOutcome::Failed(msg);
            }
        }
    }
}

/// `Failed` 时的错误文本经此透出；默认忽略，宿主可覆写观察。
pub fn on_batch_error(_message: &str) {}

/// [`drain_available`] 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainOutcome {
    /// 通道已完结（Done/断开）。
    Finished,
    /// 仍有批次在路上，稍后再来。
    Pending,
    /// 读取失败，携带错误串。
    Failed(String),
}

/// 与系统 git CLI 的对照校验（docs/plan.md §6.2「辅以 git rev-list 结果
/// 缓存校验」；任务验收：count 与前几条 hash 顺序一致）。
pub mod verify {
    use super::*;

    /// `git rev-list` 输出的哈希序列。`order` 直接传 `--topo-order` /
    /// `--date-order`；传 `None` 为默认顺序。
    fn rev_list(repo: &Path, order: Option<&str>, extra: &[&str]) -> Result<Vec<String>, String> {
        let mut args: Vec<&str> = vec!["rev-list"];
        if let Some(o) = order {
            args.push(o);
        }
        args.extend_from_slice(extra);
        args.push("HEAD");
        let out = Command::new("git")
            .args(&args)
            .current_dir(repo)
            .output()
            .map_err(|err| format!("spawn git rev-list: {err}"))?;
        if !out.status.success() {
            return Err(format!(
                "git rev-list failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect())
    }

    /// 校验报告（如实记录每项对齐结果，供 bench 输出与测试断言）。
    #[derive(Debug, Default, Clone, PartialEq, Eq)]
    pub struct VerifyReport {
        pub engine_count: usize,
        pub git_count: usize,
        pub count_ok: bool,
        /// 引擎首条 == git rev-list 首条（== HEAD）。
        pub first_hash_ok: bool,
        /// 哈希集合完全一致。
        pub set_ok: bool,
        /// 与 `git rev-list --date-order` 逐位一致（时间单调仓库成立）。
        pub date_order_ok: bool,
        /// 引擎序满足「每个父提交的所有子提交先于它出现」。
        pub children_before_parents_ok: bool,
        pub git_error: Option<String>,
    }

    impl VerifyReport {
        pub fn all_ok(&self) -> bool {
            self.count_ok
                && self.first_hash_ok
                && self.set_ok
                && self.date_order_ok
                && self.children_before_parents_ok
        }
    }

    /// 用系统 git CLI 对照校验引擎输出。`engine_rows` 为 [`CommitRow`] 序列
    /// （须已完整读到 Done）。在 1M 仓库上 rev-list 全量遍历约数十秒，
    /// 校验入口传 `git_scope_limit` 限制 git 侧条数与引擎对齐。
    pub fn verify_against_git_cli(
        repo: &Path,
        engine_rows: &[CommitRow],
        git_scope_limit: usize,
    ) -> VerifyReport {
        let mut report = VerifyReport {
            engine_count: engine_rows.len(),
            ..Default::default()
        };
        let limit_s = git_scope_limit.to_string();

        // count：`git rev-list --count --max-count=N HEAD`。
        match rev_list(repo, None, &["--count", "--max-count", &limit_s]) {
            Ok(lines) => {
                report.git_count = lines.first().and_then(|l| l.parse().ok()).unwrap_or(0);
                report.count_ok = report.git_count == engine_rows.len();
            }
            Err(err) => {
                report.git_error = Some(err);
                return report;
            }
        }

        let engine_hashes: Vec<&str> = engine_rows.iter().map(|r| r.oid.as_str()).collect();
        if let Some(first) = engine_hashes.first() {
            report.first_hash_ok = rev_list(repo, None, &["--max-count", "1"])
                .map(|g| g.first().map(String::as_str) == Some(*first))
                .unwrap_or(false);
        }

        // 集合一致（引擎条数范围内）。
        match rev_list(repo, None, &["--max-count", &limit_s]) {
            Ok(git_hashes) => {
                let mut a = engine_hashes.clone();
                a.sort_unstable();
                let mut b: Vec<&str> = git_hashes.iter().map(String::as_str).collect();
                b.sort_unstable();
                report.set_ok = a == b;
                // date-order 逐位对照（引擎即按该语义流式产出）。
                if let Ok(date_order) = rev_list(repo, Some("--date-order"), &["--max-count", &limit_s]) {
                    report.date_order_ok =
                        engine_hashes.iter().copied().eq(date_order.iter().map(|s| s.as_str()));
                }
            }
            Err(err) => {
                report.git_error = Some(err);
                return report;
            }
        }

        // 子先父后：以 git 视角的父子图为准（--max-count 内）。
        if let Ok(log) = rev_list_parents(repo, git_scope_limit) {
            let position: HashMap<&str, usize> = engine_hashes
                .iter()
                .enumerate()
                .map(|(i, h)| (*h, i))
                .collect();
            report.children_before_parents_ok = log.iter().all(|(child, parents)| {
                parents.iter().all(|p| match (position.get(child.as_str()), position.get(p.as_str())) {
                    (Some(&c), Some(&p)) => c < p, // 子提交位置更靠前
                    // 引擎窗口外的条目不参与判断。
                    _ => true,
                })
            });
        }
        report
    }

    /// `git rev-list --parents`：每行 `child parent1 parent2...`。
    fn rev_list_parents(repo: &Path, max_count: usize) -> Result<Vec<(String, Vec<String>)>, String> {
        let out = Command::new("git")
            .args(["rev-list", "--parents", "--max-count", &max_count.to_string(), "HEAD"])
            .current_dir(repo)
            .output()
            .map_err(|err| format!("spawn git rev-list --parents: {err}"))?;
        if !out.status.success() {
            return Err(format!(
                "git rev-list --parents failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let mut parts = l.split_whitespace();
                let child = parts.next()?.to_string();
                Some((child, parts.map(String::from).collect()))
            })
            .collect())
    }

    /// 便捷序列化一行摘要（bench/日志用）。
    pub fn summarize(report: &VerifyReport) -> String {
        let _ = std::io::stderr().flush();
        format!(
            "verify: engine={} git={} count_ok={} first_ok={} set_ok={} date_order_ok={} children_first_ok={} err={:?}",
            report.engine_count,
            report.git_count,
            report.count_ok,
            report.first_hash_ok,
            report.set_ok,
            report.date_order_ok,
            report.children_before_parents_ok,
            report.git_error
        )
    }
}
