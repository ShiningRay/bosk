//! My Work 跨仓库收件箱 Hub（issue #68 / docs/plan.md §10.14 P3）。
//!
//! - 后台线程读取 OS keychain token 并调用 GraphQL `get_my_work`（单次查询
//!   拉取我的 PR / 待我 review / assigned）；不阻塞 UI；
//! - 快照（[`MyWorkSnapshot`]）供 Workbench 收件箱视图轮询；筛选在客户端
//!   完成（[`MyWorkFilter`]）；
//! - 与 `PrHub` 同纪律：网络 IO 全在后台线程，token 不进入 Hub 字段 / 日志，
//!   错误经 `GitHubError` 分类后脱敏展示。

use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use github::{
    GitHubClient, GitHubError, GitHubHost, MyWorkFilter, MyWorkItem, SecretToken, TokenStore,
    filter_my_work,
};

/// My Work 自动刷新最小间隔（打开收件箱后后台轮询限频）。
pub const MY_WORK_AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// My Work API 抽象（测试注入 fake，记录调用）。
pub trait MyWorkApi: Send + Sync {
    fn my_work(&self) -> Result<Vec<MyWorkItem>, GitHubError>;
}

/// 生产实现：包装 `github::GitHubClient::get_my_work`。
pub struct GitHubMyWorkApi {
    client: GitHubClient,
}

impl GitHubMyWorkApi {
    pub fn new(client: GitHubClient) -> Self {
        Self { client }
    }
}

impl MyWorkApi for GitHubMyWorkApi {
    fn my_work(&self) -> Result<Vec<MyWorkItem>, GitHubError> {
        self.client.get_my_work()
    }
}

/// 测试注入：从 host + token 构造 My Work API。
pub type MyWorkApiFactory =
    Arc<dyn Fn(GitHubHost, SecretToken) -> Result<Arc<dyn MyWorkApi>, GitHubError> + Send + Sync>;

/// My Work Hub 选项。
#[derive(Clone)]
pub struct MyWorkOptions {
    pub auto_refresh: Duration,
    pub api_factory: Option<MyWorkApiFactory>,
}

impl Default for MyWorkOptions {
    fn default() -> Self {
        Self {
            auto_refresh: MY_WORK_AUTO_REFRESH_INTERVAL,
            api_factory: None,
        }
    }
}

impl fmt::Debug for MyWorkOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MyWorkOptions")
            .field("auto_refresh", &self.auto_refresh)
            .field("has_factory", &self.api_factory.is_some())
            .finish()
    }
}

/// My Work 加载阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MyWorkPhase {
    /// 尚未打开 / 尚未加载。
    Idle,
    Loading,
    Ready,
    NotConnected {
        host: String,
    },
    Error(String),
}

/// My Work Hub 一致性快照（UI 轮询；revision 变化才应用）。
#[derive(Clone)]
pub struct MyWorkSnapshot {
    pub revision: u64,
    pub phase: MyWorkPhase,
    pub loading: bool,
    pub items: Arc<Vec<MyWorkItem>>,
    pub filter: MyWorkFilter,
    pub error: Option<String>,
    pub updated_at: Option<Instant>,
    pub login: String,
}

impl MyWorkSnapshot {
    pub fn is_ready(&self) -> bool {
        self.phase == MyWorkPhase::Ready
    }

    /// 当前筛选下的条目。
    pub fn filtered_items(&self) -> Vec<MyWorkItem> {
        filter_my_work(&self.items, self.filter)
    }

    /// 某筛选器下的条目数（筛选按钮徽标用）。
    pub fn count_for(&self, filter: MyWorkFilter) -> usize {
        filter_my_work(&self.items, filter).len()
    }
}

struct MyWorkInner {
    revision: u64,
    phase: MyWorkPhase,
    loading: bool,
    items: Arc<Vec<MyWorkItem>>,
    filter: MyWorkFilter,
    error: Option<String>,
    updated_at: Option<Instant>,
    login: String,
    last_refresh: Option<Instant>,
    active: bool,
    generation: u64,
    api: Option<Arc<dyn MyWorkApi>>,
}

impl MyWorkInner {
    fn snapshot(&self) -> MyWorkSnapshot {
        MyWorkSnapshot {
            revision: self.revision,
            phase: self.phase.clone(),
            loading: self.loading,
            items: Arc::clone(&self.items),
            filter: self.filter,
            error: self.error.clone(),
            updated_at: self.updated_at,
            login: self.login.clone(),
        }
    }

    fn bump(&mut self) {
        self.revision += 1;
    }
}

/// Cross-repo My Work hub（后台加载 + 快照）。
pub struct MyWorkHub {
    token_store: Arc<dyn TokenStore>,
    configured_host: String,
    options: MyWorkOptions,
    inner: Mutex<MyWorkInner>,
}

impl fmt::Debug for MyWorkHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        f.debug_struct("MyWorkHub")
            .field("revision", &inner.revision)
            .field("loading", &inner.loading)
            .field("items", &inner.items.len())
            .finish()
    }
}

impl MyWorkHub {
    pub fn new_production(
        token_store: Arc<dyn TokenStore>,
        configured_host: impl Into<String>,
        login: impl Into<String>,
        options: MyWorkOptions,
    ) -> Arc<Self> {
        Arc::new(Self {
            token_store,
            configured_host: configured_host.into(),
            options,
            inner: Mutex::new(MyWorkInner {
                revision: 0,
                phase: MyWorkPhase::Idle,
                loading: false,
                items: Arc::new(Vec::new()),
                filter: MyWorkFilter::All,
                error: None,
                updated_at: None,
                login: login.into(),
                last_refresh: None,
                active: false,
                generation: 0,
                api: None,
            }),
        })
    }

    /// 测试 / 注入路径：直接给定 API（不触碰 keychain）。
    pub fn new_with_api(
        api: Arc<dyn MyWorkApi>,
        login: impl Into<String>,
        options: MyWorkOptions,
    ) -> Arc<Self> {
        let mut inner = MyWorkInner {
            revision: 0,
            phase: MyWorkPhase::Idle,
            loading: false,
            items: Arc::new(Vec::new()),
            filter: MyWorkFilter::All,
            error: None,
            updated_at: None,
            login: login.into(),
            last_refresh: None,
            active: false,
            generation: 0,
            api: Some(api),
        };
        inner.bump();
        Arc::new(Self {
            token_store: Arc::new(github::MemoryTokenStore::new()),
            configured_host: "github.com".to_string(),
            options,
            inner: Mutex::new(inner),
        })
    }

    pub fn snapshot(&self) -> MyWorkSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    /// 激活收件箱（首次打开时调用；之后自动轮询才会触发）。
    pub fn activate(self: &Arc<Self>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active = true;
    }

    /// 切换筛选（客户端过滤，不触发网络请求）。
    pub fn set_filter(self: &Arc<Self>, filter: MyWorkFilter) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.filter == filter {
            return;
        }
        inner.filter = filter;
        inner.bump();
    }

    /// 手动 / 首次刷新（强制，不受自动刷新间隔限制）。
    pub fn refresh(self: &Arc<Self>) -> bool {
        let plan = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.active = true;
            if inner.loading {
                return false;
            }
            inner.generation += 1;
            inner.loading = true;
            inner.error = None;
            inner.phase = MyWorkPhase::Loading;
            inner.last_refresh = Some(Instant::now());
            inner.bump();
            (
                inner.generation,
                inner.api.clone(),
                inner.login.clone(),
                self.configured_host.clone(),
            )
        };
        let (generation, api, login, configured_host) = plan;
        let token_store = Arc::clone(&self.token_store);
        let factory = self.options.api_factory.clone();
        let hub = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("bosk-my-work".into())
            .spawn(move || {
                let api = match api {
                    Some(api) => Some(api),
                    None => match build_api(&token_store, &configured_host, factory) {
                        Ok(Some(api)) => Some(api),
                        Ok(None) => {
                            hub.finish(
                                generation,
                                Err(MyWorkPhase::NotConnected {
                                    host: configured_host,
                                }),
                            );
                            return;
                        }
                        Err(message) => {
                            hub.finish(generation, Err(MyWorkPhase::Error(message)));
                            return;
                        }
                    },
                };
                let Some(api) = api else {
                    hub.finish(
                        generation,
                        Err(MyWorkPhase::Error("无法构造 My Work API".to_string())),
                    );
                    return;
                };
                let result = api
                    .my_work()
                    .map_err(|err| MyWorkPhase::Error(format_api_error(&err)));
                hub.finish(generation, result.map(|items| (items, login)));
            });
        if let Err(err) = spawned {
            self.finish(
                generation,
                Err(MyWorkPhase::Error(format!("无法启动 My Work 线程：{err}"))),
            );
            false
        } else {
            true
        }
    }

    /// 自动刷新（限频；仅在收件箱已激活后生效）。
    pub fn maybe_auto_refresh(self: &Arc<Self>) -> bool {
        let due = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !inner.active || inner.loading || self.options.auto_refresh.is_zero() {
                false
            } else {
                let due = inner
                    .last_refresh
                    .is_none_or(|last| last.elapsed() >= self.options.auto_refresh);
                if due {
                    inner.last_refresh = Some(Instant::now());
                }
                due
            }
        };
        if due { self.refresh() } else { false }
    }

    fn finish(&self, generation: u64, result: Result<(Vec<MyWorkItem>, String), MyWorkPhase>) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.generation != generation {
            return;
        }
        inner.loading = false;
        match result {
            Ok((items, login)) => {
                inner.items = Arc::new(items);
                inner.error = None;
                inner.phase = MyWorkPhase::Ready;
                inner.updated_at = Some(Instant::now());
                if !login.is_empty() {
                    inner.login = login;
                }
            }
            Err(MyWorkPhase::NotConnected { host }) => {
                inner.phase = MyWorkPhase::NotConnected { host };
                inner.error = None;
                inner.items = Arc::new(Vec::new());
            }
            Err(MyWorkPhase::Error(message)) => {
                inner.phase = MyWorkPhase::Error(message.clone());
                inner.error = Some(message);
            }
            Err(MyWorkPhase::Idle | MyWorkPhase::Loading | MyWorkPhase::Ready) => {}
        }
        inner.bump();
    }
}

fn format_api_error(err: &GitHubError) -> String {
    match err {
        GitHubError::AuthExpired => {
            "GitHub 认证已过期或 token 无效：请到 Preferences → Accounts 重新连接".to_string()
        }
        GitHubError::RateLimited { .. } => format!("{err}（已退避，稍后自动重试或手动刷新）"),
        other => other.to_string(),
    }
}

fn build_api(
    token_store: &Arc<dyn TokenStore>,
    configured_host: &str,
    factory: Option<MyWorkApiFactory>,
) -> Result<Option<Arc<dyn MyWorkApi>>, String> {
    let host = match GitHubHost::parse(configured_host) {
        Ok(host) => host,
        Err(_) => GitHubHost::github_com(),
    };
    let token = match github::load_host_token(token_store.as_ref(), &host) {
        Ok(Some(token)) => token,
        Ok(None) => return Ok(None),
        Err(err) => return Err(format!("读取 keychain token 失败：{err}")),
    };
    let api = match factory {
        Some(factory) => factory(host, token).map_err(|err| format_api_error(&err))?,
        None => {
            let client =
                GitHubClient::with_token(host, token).map_err(|err| format_api_error(&err))?;
            Arc::new(GitHubMyWorkApi::new(client))
        }
    };
    Ok(Some(api))
}
