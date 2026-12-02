use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::{Method, StatusCode};
use serde_json::Value;

use crate::manifest::RateLimit;
use crate::{Error, Result};

const HOST: &str = "api.github.com";
const ACCEPT_VALUE: &str = "application/vnd.github+json";
const API_VERSION: &str = "2022-11-28";
/// Environment variable holding an optional GitHub token. When set and
/// non-empty, it is sent as a bearer token to raise the rate limit from the
/// anonymous 60 to the authenticated 5,000 requests per hour.
pub const TOKEN_ENV: &str = "GITHUB_TOKEN";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestPolicy {
    pub method: &'static str,
    pub host: &'static str,
    pub authorization: bool,
    pub redirects: bool,
    pub proxies: bool,
}

pub fn request_policy(authorization: bool) -> RequestPolicy {
    RequestPolicy {
        method: "GET",
        host: HOST,
        authorization,
        redirects: false,
        proxies: false,
    }
}

pub trait GithubApi {
    fn get(&mut self, endpoint: &str) -> Result<Value>;
    fn prime_rate_limit(&mut self) -> Result<()> {
        Ok(())
    }
    fn rate_limit(&self) -> RateLimit;
    fn requests(&self) -> u64;
}

pub struct GithubClient {
    client: Client,
    authenticated: bool,
    rate_limit: RateLimit,
    requests: u64,
}

impl GithubClient {
    /// Builds a client authenticated with `GITHUB_TOKEN` when it is set and
    /// non-empty, anonymous otherwise.
    pub fn new() -> Result<Self> {
        let token = std::env::var(TOKEN_ENV)
            .ok()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty());
        Self::with_token(token.as_deref())
    }

    pub fn with_token(token: Option<&str>) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(ACCEPT_VALUE));
        headers.insert(USER_AGENT, HeaderValue::from_static("forge-sync/0.1"));
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static(API_VERSION),
        );
        if let Some(token) = token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| Error::Usage(format!("{TOKEN_ENV} is not a valid header value")))?;
            value.set_sensitive(true);
            headers.insert(AUTHORIZATION, value);
        }
        let client = Client::builder()
            .default_headers(headers)
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .https_only(true)
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| Error::Remote("could not initialize GitHub HTTPS client".to_owned()))?;
        Ok(Self {
            client,
            authenticated: token.is_some(),
            rate_limit: RateLimit::default(),
            requests: 0,
        })
    }

    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    fn update_rate(&mut self, headers: &HeaderMap) {
        let number = |name: &str| headers.get(name)?.to_str().ok()?.parse().ok();
        self.rate_limit = RateLimit {
            limit: number("x-ratelimit-limit"),
            remaining: number("x-ratelimit-remaining"),
            reset_epoch: number("x-ratelimit-reset").map(i64::from),
        };
    }
}

impl GithubApi for GithubClient {
    fn get(&mut self, endpoint: &str) -> Result<Value> {
        if !endpoint.starts_with('/') || endpoint.starts_with("//") || endpoint.contains("://") {
            return Err(Error::Remote(
                "refused invalid internally generated GitHub endpoint".to_owned(),
            ));
        }
        if self
            .rate_limit
            .remaining
            .is_some_and(|remaining| remaining <= 2)
        {
            return Err(Error::RateLimited(self.rate_limit.remaining.unwrap_or(0)));
        }
        let url = format!("https://{HOST}{endpoint}");
        let response = self
            .client
            .request(Method::GET, url)
            .send()
            .map_err(|_| Error::Remote("GitHub HTTPS request failed".to_owned()))?;
        self.requests += 1;
        self.update_rate(response.headers());
        if response.status() == StatusCode::UNAUTHORIZED && self.authenticated {
            return Err(Error::Remote(format!(
                "GitHub rejected the token in {TOKEN_ENV} (HTTP 401)"
            )));
        }
        if response.status().is_redirection() {
            return Err(Error::Remote("GitHub redirect refused".to_owned()));
        }
        if response.status() == StatusCode::FORBIDDEN && self.rate_limit.remaining == Some(0) {
            return Err(Error::RateLimited(0));
        }
        if !response.status().is_success() {
            return Err(Error::Remote(format!(
                "GitHub returned HTTP {}",
                response.status().as_u16()
            )));
        }
        response.json().map_err(|_| Error::Json {
            context: "GitHub response".to_owned(),
        })
    }

    fn prime_rate_limit(&mut self) -> Result<()> {
        let value = self.get("/rate_limit")?;
        let core = value
            .pointer("/resources/core")
            .ok_or_else(|| Error::Json {
                context: "GitHub rate-limit response".to_owned(),
            })?;
        self.rate_limit = RateLimit {
            limit: core
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| v.try_into().ok()),
            remaining: core
                .get("remaining")
                .and_then(Value::as_u64)
                .and_then(|v| v.try_into().ok()),
            reset_epoch: core.get("reset").and_then(Value::as_i64),
        };
        Ok(())
    }

    fn rate_limit(&self) -> RateLimit {
        self.rate_limit.clone()
    }
    fn requests(&self) -> u64 {
        self.requests
    }
}

pub fn encode_path_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_builds() {
        // Building the rustls client loads the platform trust store; this
        // must succeed without network access.
        assert!(GithubClient::with_token(None).is_ok());
    }

    #[test]
    fn token_is_optional() {
        assert!(!GithubClient::with_token(None).unwrap().authenticated());
        assert!(GithubClient::with_token(Some("ghp_example"))
            .unwrap()
            .authenticated());
        assert!(GithubClient::with_token(Some("bad\ntoken")).is_err());
    }

    #[test]
    fn policy_is_fixed_read_only() {
        for authorization in [false, true] {
            assert_eq!(
                request_policy(authorization),
                RequestPolicy {
                    method: "GET",
                    host: "api.github.com",
                    authorization,
                    redirects: false,
                    proxies: false,
                }
            );
        }
    }
}
