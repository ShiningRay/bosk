//! 每主机串行化的凭据代理（包装 `git_engine::remote::CredentialProvider`）。
//!
//! 一次批量运行共享一个 [`HostCredentialBroker`]：
//! - **host-keyed 缓存**：相同 host 的同类 askpass 询问（Username / Password /
//!   Passphrase）只向底层 provider 询问一次，结果在本次运行内复用；
//! - **single-flight 锁**：同一 host 的凭据询问由独立互斥锁串行化，多个仓库
//!   同时命中同一 host 时不会并发弹多个窗；不同 host 互不阻塞；
//! - 拒答（`None`）也会被缓存，避免同一主机在本次运行内反复弹窗；
//! - 凭据明文不写日志/错误，也不出现在统计里。
//!
//! `GIT_TERMINAL_PROMPT=0` 与 `GIT_ASKPASS` 桥由 `git-engine::remote` 负责；
//! 本模块只实现 `CredentialProvider` 侧的 host 维度缓存与串行化。

use std::collections::HashMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use git_engine::{AskpassRequest, CredentialProvider};

/// 凭据代理统计（供观测/测试；不含任何凭据内容）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CredentialBrokerStats {
    /// 底层 provider 实际收到的询问次数（未命中缓存）。
    pub inner_calls: u64,
    /// 命中缓存的 askpass 询问次数。
    pub cache_hits: u64,
    /// 至少触发过一次底层询问的不同 host 数（一次批量运行中每 host 至多一次
    /// 凭据协商会话）。
    pub prompted_hosts: u64,
}

/// askpass 询问类别（缓存键的一部分；Username 与 Password 不能混用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PromptKind {
    Username,
    Password,
    Passphrase,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    kind: PromptKind,
    /// 仅 `Other` 使用：避免不同自定义提示互相串答案。
    prompt: Option<String>,
}

impl CacheKey {
    fn for_request(request: &AskpassRequest) -> Self {
        let lower = request.prompt.to_ascii_lowercase();
        let kind = if lower.contains("username") || lower.contains("user for") {
            PromptKind::Username
        } else if lower.contains("passphrase") {
            PromptKind::Passphrase
        } else if lower.contains("password") || request.is_secret {
            PromptKind::Password
        } else {
            PromptKind::Other
        };
        let prompt = if kind == PromptKind::Other {
            Some(request.prompt.clone())
        } else {
            None
        };
        Self { kind, prompt }
    }
}

#[derive(Debug, Default)]
struct HostCache {
    entries: HashMap<CacheKey, Option<String>>,
    prompted: bool,
}

/// 包装任意 [`CredentialProvider`] 的每主机缓存 + single-flight 代理。
pub struct HostCredentialBroker {
    inner: Arc<dyn CredentialProvider>,
    hosts: Mutex<HashMap<String, Arc<Mutex<HostCache>>>>,
    inner_calls: AtomicU64,
    cache_hits: AtomicU64,
    prompted_hosts: AtomicU64,
}

impl fmt::Debug for HostCredentialBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostCredentialBroker")
            .field("stats", &self.stats())
            .finish_non_exhaustive()
    }
}

impl HostCredentialBroker {
    /// 包装底层 provider；同一批量运行应共享同一个 broker 实例。
    pub fn new(inner: Arc<dyn CredentialProvider>) -> Self {
        Self {
            inner,
            hosts: Mutex::new(HashMap::new()),
            inner_calls: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            prompted_hosts: AtomicU64::new(0),
        }
    }

    /// 当前统计快照。
    pub fn stats(&self) -> CredentialBrokerStats {
        CredentialBrokerStats {
            inner_calls: self.inner_calls.load(Ordering::Relaxed),
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            prompted_hosts: self.prompted_hosts.load(Ordering::Relaxed),
        }
    }

    fn host_for(&self, request: &AskpassRequest) -> String {
        host_from_prompt(&request.prompt)
            .unwrap_or_else(|| format!("unknown:{}", request.prompt.trim()))
    }

    fn host_cache(&self, host: &str) -> Arc<Mutex<HostCache>> {
        let mut hosts = self
            .hosts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        hosts
            .entry(host.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(HostCache::default())))
            .clone()
    }
}

impl CredentialProvider for HostCredentialBroker {
    fn answer(&self, request: &AskpassRequest) -> Option<String> {
        let host = self.host_for(request);
        let cache = self.host_cache(&host);
        // 同一 host 全程串行：拿不到 host 锁时等待，不前并发弹窗。
        let mut guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = CacheKey::for_request(request);
        if let Some(cached) = guard.entries.get(&key) {
            self.cache_hits.fetch_add(1, Ordering::Relaxed);
            return cached.clone();
        }
        if !guard.prompted {
            guard.prompted = true;
            self.prompted_hosts.fetch_add(1, Ordering::Relaxed);
        }
        self.inner_calls.fetch_add(1, Ordering::Relaxed);
        let answer = self.inner.answer(request);
        guard.entries.insert(key, answer.clone());
        answer
    }
}

/// 从 git askpass 提示中提取 host[:port]（去 userinfo、ASCII 小写）。
///
/// 例：`Username for 'https://user@github.com': ` → `github.com`；
/// `Password for 'http://127.0.0.1:51234': ` → `127.0.0.1:51234`。
/// 无 URL 的提示返回 `None`（调用方用提示原文作为独立缓存域）。
pub fn host_from_prompt(prompt: &str) -> Option<String> {
    let scheme = prompt.find("://")?;
    let after = &prompt[scheme + 3..];
    let end = after
        .find(|c: char| {
            c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\'' | '"' | ')' | '>')
        })
        .unwrap_or(after.len());
    let authority = &after[..end];
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    if host_port.is_empty() {
        None
    } else {
        Some(host_port.to_ascii_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
    use std::time::Duration;

    fn request(prompt: &str, is_secret: bool) -> AskpassRequest {
        AskpassRequest {
            prompt: prompt.to_string(),
            is_secret,
        }
    }

    #[test]
    fn host_parser_handles_userinfo_and_ports() {
        assert_eq!(
            host_from_prompt("Username for 'https://github.com': ").as_deref(),
            Some("github.com")
        );
        assert_eq!(
            host_from_prompt("Password for 'https://user@example.com:8443/repo.git': ").as_deref(),
            Some("example.com:8443")
        );
        assert_eq!(
            host_from_prompt("Password for 'http://127.0.0.1:51234': ").as_deref(),
            Some("127.0.0.1:51234")
        );
        assert_eq!(host_from_prompt("Enter passphrase for key '/tmp/id': "), None);
    }

    #[test]
    fn same_host_is_serialized_cached_and_counted() {
        struct SlowProvider {
            active: AtomicUsize,
            max_active: AtomicUsize,
            calls: AtomicUsize,
        }
        impl CredentialProvider for SlowProvider {
            fn answer(&self, request: &AskpassRequest) -> Option<String> {
                let now = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_active.fetch_max(now, Ordering::SeqCst);
                self.calls.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(40));
                self.active.fetch_sub(1, Ordering::SeqCst);
                if request.is_secret {
                    Some("pw".into())
                } else {
                    Some("user".into())
                }
            }
        }
        let provider = Arc::new(SlowProvider {
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            calls: AtomicUsize::new(0),
        });
        let broker = Arc::new(HostCredentialBroker::new(provider.clone()));
        let mut threads = Vec::new();
        for _ in 0..4 {
            let broker = broker.clone();
            threads.push(thread::spawn(move || {
                broker.answer(&request(
                    "Username for 'https://example.com': ",
                    false,
                ))
            }));
        }
        for handle in threads {
            assert_eq!(handle.join().unwrap().as_deref(), Some("user"));
        }
        // 同一 host 的并发询问只触发一次底层 provider 调用，且无并发窗口。
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
        let stats = broker.stats();
        assert_eq!(stats.inner_calls, 1);
        assert_eq!(stats.cache_hits, 3);
        assert_eq!(stats.prompted_hosts, 1);
        // Password 是不同询问类别，需要再问一次；之后的重复询问命中缓存。
        let password = request("Password for 'https://user@example.com': ", true);
        assert_eq!(broker.answer(&password).as_deref(), Some("pw"));
        assert_eq!(broker.answer(&password).as_deref(), Some("pw"));
        assert_eq!(broker.stats().inner_calls, 2);
        assert_eq!(broker.stats().cache_hits, 4);
        assert_eq!(broker.stats().prompted_hosts, 1);
    }
}
