//! HTTP 客户端封装：超时、User-Agent、重定向、大小上限、流式下载与取消、URL 脱敏。

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    net::IpAddr,
    path::Path,
    time::Duration,
};

use reqwest::{
    StatusCode, Url,
    blocking::{Client, Response},
    header::{ACCEPT, CONTENT_LENGTH},
};

use ring::digest::{Context, SHA256};

use crate::{config::UpdaterConfig, error::UpdaterError, hash::hex_lower};

pub(crate) const USER_AGENT: &str = concat!("bosk-updater/", env!("CARGO_PKG_VERSION"));

pub(crate) fn build_client(config: &UpdaterConfig) -> Result<Client, UpdaterError> {
    Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(config.connect_timeout)
        .timeout(config.request_timeout)
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .map_err(|e| UpdaterError::Transport {
            context: "构建 HTTP 客户端".to_string(),
            message: e.to_string(),
        })
}

/// 校验 URL scheme：HTTPS 允许；HTTP 仅允许回环（localhost / 127.x / ::1）
/// 或显式 `allow_insecure_http`。
pub(crate) fn parse_checked_url(url: &str, allow_insecure_http: bool) -> Result<Url, UpdaterError> {
    let parsed = Url::parse(url).map_err(|e| UpdaterError::InvalidUrl(format!("{url}：{e}")))?;
    match parsed.scheme() {
        "https" => Ok(parsed),
        "http" => {
            if allow_insecure_http || host_is_loopback(&parsed) {
                Ok(parsed)
            } else {
                Err(UpdaterError::InsecureUrl(redacted_url(&parsed)))
            }
        }
        other => Err(UpdaterError::InvalidUrl(format!(
            "不支持的 URL scheme `{other}`（仅支持 https，或回环 http）"
        ))),
    }
}

fn host_is_loopback(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") || host.eq_ignore_ascii_case("::1") || host == "[::1]"
    {
        return true;
    }
    host.parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// 去除 URL 中的 userinfo、query 与 fragment，防止凭据/token 进入错误消息或状态文件。
pub fn redacted_url(url: &Url) -> String {
    let mut clean = url.clone();
    let _ = clean.set_username("");
    let _ = clean.set_password(None);
    clean.set_query(None);
    clean.set_fragment(None);
    clean.to_string()
}

/// token 只发往与 endpoint 同 host 且同端口的 URL，防止恶意 manifest 把下载重定向到外部主机窃取 token。
pub(crate) fn token_for_target<'a>(
    config: &'a UpdaterConfig,
    endpoint: &Url,
    target: &Url,
) -> Option<&'a str> {
    let token = config.bearer_token.as_deref()?;
    if endpoint.host_str() == target.host_str()
        && endpoint.port_or_known_default() == target.port_or_known_default()
    {
        Some(token)
    } else {
        None
    }
}

fn map_reqwest_error(err: reqwest::Error, context: &str, url: &Url) -> UpdaterError {
    if err.is_timeout() {
        UpdaterError::Timeout {
            context: format!("{context}（{}）", redacted_url(url)),
        }
    } else {
        let msg = redact_text(&err.to_string(), url);
        UpdaterError::Transport {
            context: context.to_string(),
            message: msg,
        }
    }
}

fn map_body_io_error(err: io::Error, context: &str, url: &Url) -> UpdaterError {
    let is_timeout = err.kind() == io::ErrorKind::TimedOut
        || err
            .get_ref()
            .and_then(|e| e.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout);
    if is_timeout {
        UpdaterError::Timeout {
            context: format!("{context}（{}）", redacted_url(url)),
        }
    } else {
        UpdaterError::Transport {
            context: context.to_string(),
            message: redact_text(&err.to_string(), url),
        }
    }
}

fn redact_text(text: &str, url: &Url) -> String {
    let full = url.as_str();
    let redacted = redacted_url(url);
    text.replace(full, &redacted)
        .replace(full.trim_end_matches('/'), redacted.trim_end_matches('/'))
}

fn check_cancel(cancel: Option<&task_scheduler::CancelToken>) -> Result<(), UpdaterError> {
    if cancel.is_some_and(|t| t.is_cancelled()) {
        Err(UpdaterError::Cancelled)
    } else {
        Ok(())
    }
}

fn read_snippet(response: Response, max_read: u64) -> String {
    let mut limited = response.take(max_read);
    let mut buf = Vec::new();
    let _ = limited.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    let trimmed = text.trim();
    let truncated: String = trimmed.chars().take(300).collect();
    // 防止响应里反射 URL query token。
    truncated
        .split_whitespace()
        .map(|tok| {
            if tok.starts_with("http://") || tok.starts_with("https://") {
                Url::parse(tok)
                    .map(|u| redacted_url(&u))
                    .unwrap_or_else(|_| "<url>".to_string())
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn http_status_error(status: StatusCode, url: &Url, response: Response) -> UpdaterError {
    let body = read_snippet(response, 16 * 1024);
    UpdaterError::HttpStatus {
        status: status.as_u16(),
        url: redacted_url(url),
        body,
    }
}

/// 有界字节 GET 的参数。
pub(crate) struct BoundedGet<'a> {
    /// 目标 URL。
    pub url: &'a Url,
    /// 最大响应字节数。
    pub max_bytes: u64,
    /// 错误上下文描述。
    pub context: &'a str,
    /// Accept 头。
    pub accept: &'a str,
    /// 超时。
    pub timeout: Duration,
}

/// GET 有界字节响应（manifest / `.sha256` / `SHA256SUMS` / `.sig` sidecar 使用）。
pub(crate) fn get_bounded_bytes(
    client: &Client,
    config: &UpdaterConfig,
    endpoint: &Url,
    req_opts: BoundedGet<'_>,
    cancel: Option<&task_scheduler::CancelToken>,
) -> Result<Vec<u8>, UpdaterError> {
    let BoundedGet {
        url,
        max_bytes,
        context,
        accept,
        timeout,
    } = req_opts;
    check_cancel(cancel)?;
    parse_checked_url(url.as_str(), config.allow_insecure_http)?;
    let mut req = client
        .get(url.clone())
        .header(ACCEPT, accept)
        .timeout(timeout);
    if let Some(token) = token_for_target(config, endpoint, url) {
        req = req.bearer_auth(token);
    }
    let mut resp = req.send().map_err(|e| map_reqwest_error(e, context, url))?;
    if !resp.status().is_success() {
        return Err(http_status_error(resp.status(), url, resp));
    }
    if let Some(len) = resp.content_length()
        && len > max_bytes
    {
        return Err(UpdaterError::ResponseTooLarge {
            limit: max_bytes,
            context: context.to_string(),
        });
    }
    let mut out = Vec::with_capacity((max_bytes.min(256 * 1024)) as usize);
    let mut buf = [0u8; 32 * 1024];
    loop {
        check_cancel(cancel)?;
        let n = resp
            .read(&mut buf)
            .map_err(|e| map_body_io_error(e, context, url))?;
        if n == 0 {
            break;
        }
        if out.len() as u64 + n as u64 > max_bytes {
            return Err(UpdaterError::ResponseTooLarge {
                limit: max_bytes,
                context: context.to_string(),
            });
        }
        out.extend_from_slice(&buf[..n]);
    }
    Ok(out)
}

/// 隐式 sidecar 探测：HTTP 非 2xx（如 404 不存在）返回 `Ok(None)`；
/// 网络超时/传输失败同样视为未发现可选 sidecar；取消始终向上传播。
pub(crate) fn get_optional_sidecar(
    client: &Client,
    config: &UpdaterConfig,
    endpoint: &Url,
    url: &Url,
    max_bytes: u64,
    cancel: Option<&task_scheduler::CancelToken>,
) -> Result<Option<Vec<u8>>, UpdaterError> {
    match get_bounded_bytes(
        client,
        config,
        endpoint,
        BoundedGet {
            url,
            max_bytes,
            context: "签名 sidecar",
            accept: "text/plain, application/octet-stream, */*",
            timeout: config.request_timeout,
        },
        cancel,
    ) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(UpdaterError::Cancelled) => Err(UpdaterError::Cancelled),
        Err(_) => Ok(None),
    }
}

/// 下载结果统计（SHA-256 在流式写入时同步计算）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamStats {
    /// 实际写入字节数。
    pub bytes: u64,
    /// 计算出的 SHA-256（小写 hex）。
    pub sha256: String,
}

/// 流式下载参数。
pub(crate) struct StreamDownload<'a> {
    /// 下载 URL。
    pub url: &'a Url,
    /// 目标 `.part` 文件路径。
    pub part_path: &'a Path,
    /// 期望字节数（0 或 None 表示不校验大小精确值）。
    pub expected_size: Option<u64>,
    /// 最大字节上限。
    pub max_bytes: u64,
}

/// 流式下载到 `.part` 临时文件（由调用方在 sha256 与签名全部通过后改名为正式文件）。
///
/// 任一失败（HTTP 非 2xx、超限、大小不符、IO 错误、取消）都会关闭并删除 `.part` 文件，
/// 不留下半截文件。
pub(crate) fn download_stream_to_part(
    client: &Client,
    config: &UpdaterConfig,
    endpoint: &Url,
    req_opts: StreamDownload<'_>,
    progress: Option<&(dyn Fn(u64, Option<u64>) + Sync)>,
    cancel: Option<&task_scheduler::CancelToken>,
) -> Result<StreamStats, UpdaterError> {
    let StreamDownload {
        url,
        part_path,
        expected_size,
        max_bytes,
    } = req_opts;
    if let Some(parent) = part_path.parent() {
        fs::create_dir_all(parent)?;
    }
    // 若已存在旧的 .part，覆盖重写。
    let run = (|| -> Result<StreamStats, UpdaterError> {
        check_cancel(cancel)?;
        parse_checked_url(url.as_str(), config.allow_insecure_http)?;
        let mut req = client
            .get(url.clone())
            .header(ACCEPT, "application/octet-stream, */*")
            .timeout(config.download_timeout);
        if let Some(token) = token_for_target(config, endpoint, url) {
            req = req.bearer_auth(token);
        }
        let mut resp = req
            .send()
            .map_err(|e| map_reqwest_error(e, "下载产物", url))?;
        if !resp.status().is_success() {
            return Err(http_status_error(resp.status(), url, resp));
        }
        let content_len = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .or_else(|| resp.content_length());

        if let Some(cl) = content_len {
            if cl > max_bytes {
                return Err(UpdaterError::DownloadTooLarge { limit: max_bytes });
            }
            if let Some(expected) = expected_size.filter(|v| *v > 0)
                && cl != expected
            {
                return Err(UpdaterError::SizeMismatch {
                    expected,
                    actual: cl,
                });
            }
        }

        let mut file = File::create(part_path)?;
        let mut hasher = Context::new(&SHA256);
        let mut buf = [0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            check_cancel(cancel)?;
            let n = resp
                .read(&mut buf)
                .map_err(|e| map_body_io_error(e, "读取产物下载流", url))?;
            if n == 0 {
                break;
            }
            total = total.saturating_add(n as u64);
            if total > max_bytes {
                return Err(UpdaterError::DownloadTooLarge { limit: max_bytes });
            }
            if let Some(expected) = expected_size.filter(|v| *v > 0)
                && total > expected
            {
                return Err(UpdaterError::SizeMismatch {
                    expected,
                    actual: total,
                });
            }
            file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            if let Some(cb) = progress {
                cb(total, expected_size.or(content_len));
            }
        }
        file.flush()?;
        file.sync_all().ok();
        drop(file);

        if let Some(expected) = expected_size.filter(|v| *v > 0)
            && total != expected
        {
            return Err(UpdaterError::SizeMismatch {
                expected,
                actual: total,
            });
        }

        Ok(StreamStats {
            bytes: total,
            sha256: hex_lower(hasher.finish().as_ref()),
        })
    })();

    if run.is_err() {
        // 确保句柄关闭后删除残留 .part（Windows 文件被占用时删除会失败）。
        for _ in 0..5 {
            match fs::remove_file(part_path) {
                Ok(()) => break,
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(_) => std::thread::sleep(Duration::from_millis(50)),
            }
        }
    }
    run
}
