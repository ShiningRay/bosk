//! GitHub host 配置：GitHub.com 与 GitHub Enterprise。

use crate::error::GitHubError;

/// GitHub host 的端点集合（host 级配置；多账号可共享同一 host）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitHubHost {
    /// 规范化主机名（`github.com` 或 GHE 主机名；keychain account 用它）。
    pub name: String,
    /// 浏览器 / OAuth 页面基址（`https://github.com` 或 `https://<host>`）。
    pub web_base: String,
    /// REST API 基址（`https://api.github.com` 或 `https://<host>/api/v3`）。
    pub rest_base: String,
    /// GraphQL 端点（`https://api.github.com/graphql` 或
    /// `https://<host>/api/graphql`）。
    pub graphql_url: String,
    pub is_enterprise: bool,
}

impl GitHubHost {
    /// GitHub.com（api.github.com）。
    pub fn github_com() -> Self {
        Self {
            name: "github.com".to_string(),
            web_base: "https://github.com".to_string(),
            rest_base: "https://api.github.com".to_string(),
            graphql_url: "https://api.github.com/graphql".to_string(),
            is_enterprise: false,
        }
    }

    /// 解析用户填写的 host：`github.com` 或 GHE 主机名（可带
    /// `https://` 前缀 / 端口 / 末尾 `/`）。GHE 固定走
    /// `https://<host>/api/v3` 与 `https://<host>/api/graphql`。
    pub fn parse(input: &str) -> Result<Self, GitHubError> {
        let raw = input.trim();
        if raw.is_empty() {
            return Err(GitHubError::Config("GitHub host 不能为空".to_string()));
        }
        let without_scheme = raw
            .strip_prefix("https://")
            .or_else(|| raw.strip_prefix("http://"))
            .unwrap_or(raw);
        let host = without_scheme.trim_end_matches('/');
        if host.is_empty()
            || host.contains('/')
            || host.contains('?')
            || host.contains('#')
            || host.contains('@')
            || host.chars().any(char::is_whitespace)
        {
            return Err(GitHubError::Config(format!("无效的 GitHub host：{raw}")));
        }
        let host = host.to_ascii_lowercase();
        if matches!(
            host.as_str(),
            "github.com" | "www.github.com" | "api.github.com"
        ) {
            return Ok(Self::github_com());
        }
        let valid_chars = host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
        let valid_port = host.matches(':').count() <= 1;
        if !valid_chars
            || !valid_port
            || host.starts_with('.')
            || host.starts_with('-')
            || host.ends_with('.')
            || host.ends_with('-')
            || host.contains("..")
        {
            return Err(GitHubError::Config(format!("无效的 GitHub host：{raw}")));
        }
        let base = format!("https://{host}");
        Ok(Self {
            name: host.clone(),
            web_base: base.clone(),
            rest_base: format!("{base}/api/v3"),
            graphql_url: format!("{base}/api/graphql"),
            is_enterprise: true,
        })
    }

    /// 直接以基础 URL 构造端点（测试 mock server / 代理场景）：
    /// REST 基址 = `base`，GraphQL = `{base}/graphql`，OAuth 路径同
    /// GitHub.com 布局挂在 `{base}` 下。
    pub fn from_base_url(base: &str) -> Result<Self, GitHubError> {
        let base = base.trim().trim_end_matches('/');
        let Some((scheme, rest)) = base.split_once("://") else {
            return Err(GitHubError::Config(format!("无效的 API 基础地址：{base}")));
        };
        if scheme != "http" && scheme != "https" {
            return Err(GitHubError::Config(format!("无效的 API 基础地址：{base}")));
        }
        let authority = rest.split('/').next().unwrap_or("");
        if authority.is_empty() {
            return Err(GitHubError::Config(format!("无效的 API 基础地址：{base}")));
        }
        Ok(Self {
            name: authority.to_ascii_lowercase(),
            web_base: base.to_string(),
            rest_base: base.to_string(),
            graphql_url: format!("{base}/graphql"),
            is_enterprise: true,
        })
    }

    /// `POST /login/device/code`（Device Flow 发起）。
    pub fn device_code_url(&self) -> String {
        format!("{}/login/device/code", self.web_base)
    }

    /// `POST /login/oauth/access_token`（Device Flow 轮询）。
    pub fn access_token_url(&self) -> String {
        format!("{}/login/oauth/access_token", self.web_base)
    }

    /// 用户输入 `user_code` 的页面。
    pub fn verification_uri(&self) -> String {
        format!("{}/login/device", self.web_base)
    }

    /// 把 REST 相对路径拼到 `rest_base` 上（`path` 可带或不带前导 `/`）。
    pub fn rest_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.rest_base.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    /// keychain 账号名（按 host 隔离）。
    pub fn keychain_account(&self) -> &str {
        &self.name
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_dot_com_endpoints() {
        let host = GitHubHost::parse("github.com").unwrap();
        assert_eq!(host, GitHubHost::github_com());
        assert_eq!(host.rest_url("/user"), "https://api.github.com/user");
        assert_eq!(host.graphql_url, "https://api.github.com/graphql");
        assert_eq!(
            host.device_code_url(),
            "https://github.com/login/device/code"
        );
        assert_eq!(
            host.access_token_url(),
            "https://github.com/login/oauth/access_token"
        );
        assert_eq!(host.verification_uri(), "https://github.com/login/device");
        assert!(!host.is_enterprise);
    }

    #[test]
    fn enterprise_endpoints_follow_ghe_layout() {
        for input in [
            "ghe.example.com",
            "https://ghe.example.com/",
            "GHE.Example.com",
        ] {
            let host = GitHubHost::parse(input).unwrap();
            assert_eq!(host.name, "ghe.example.com");
            assert_eq!(host.rest_base, "https://ghe.example.com/api/v3");
            assert_eq!(
                host.rest_url("repos/o/r/pulls"),
                "https://ghe.example.com/api/v3/repos/o/r/pulls"
            );
            assert_eq!(host.graphql_url, "https://ghe.example.com/api/graphql");
            assert_eq!(
                host.device_code_url(),
                "https://ghe.example.com/login/device/code"
            );
            assert_eq!(
                host.access_token_url(),
                "https://ghe.example.com/login/oauth/access_token"
            );
            assert_eq!(
                host.verification_uri(),
                "https://ghe.example.com/login/device"
            );
            assert!(host.is_enterprise);
        }
        let with_port = GitHubHost::parse("ghe.example.com:8443").unwrap();
        assert_eq!(with_port.rest_base, "https://ghe.example.com:8443/api/v3");
    }

    #[test]
    fn invalid_hosts_are_rejected() {
        for bad in [
            "",
            "  ",
            "https://",
            "ghe.example.com/path",
            "user@ghe.example.com",
            "host with space",
            "a..b",
        ] {
            assert!(GitHubHost::parse(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn base_url_override_for_mock_server() {
        let host = GitHubHost::from_base_url("http://127.0.0.1:4567/").unwrap();
        assert_eq!(host.rest_url("/user"), "http://127.0.0.1:4567/user");
        assert_eq!(host.graphql_url, "http://127.0.0.1:4567/graphql");
        assert_eq!(
            host.device_code_url(),
            "http://127.0.0.1:4567/login/device/code"
        );
        assert_eq!(host.keychain_account(), "127.0.0.1:4567");
        assert!(GitHubHost::from_base_url("ftp://x").is_err());
        assert!(GitHubHost::from_base_url("not a url").is_err());
    }
}
