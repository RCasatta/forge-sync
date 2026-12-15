use std::io::Read;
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

/// How many times a request is retried after a transient failure (HTTP 5xx
/// or a transport error), on top of the first attempt.
const MAX_RETRIES: u32 = 2;
/// Delay before the first retry; doubled before each following one.
const RETRY_BASE_DELAY: Duration = Duration::from_secs(1);

/// Outcome of a single failed attempt.
enum Failure {
    /// Possibly transient: worth another attempt.
    Transient(Error),
    /// Retrying cannot help.
    Permanent(Error),
}

/// Runs `attempt` until it succeeds, fails permanently, or `MAX_RETRIES`
/// retries are exhausted, sleeping with exponential backoff between attempts.
fn with_retries<T>(
    mut attempt: impl FnMut() -> std::result::Result<T, Failure>,
    mut sleep: impl FnMut(Duration),
) -> Result<T> {
    let mut retries = 0;
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(Failure::Transient(error)) if retries < MAX_RETRIES => {
                let delay = RETRY_BASE_DELAY * 2u32.pow(retries);
                retries += 1;
                eprintln!(
                    "forge-sync: github: {error}; retrying in {}s ({retries}/{MAX_RETRIES})",
                    delay.as_secs()
                );
                sleep(delay);
            }
            Err(Failure::Transient(error) | Failure::Permanent(error)) => return Err(error),
        }
    }
}

impl GithubClient {
    fn get_once(&mut self, url: &str) -> std::result::Result<Value, Failure> {
        if self
            .rate_limit
            .remaining
            .is_some_and(|remaining| remaining <= 2)
        {
            return Err(Failure::Permanent(Error::RateLimited(
                self.rate_limit.remaining.unwrap_or(0),
            )));
        }
        let response = self.client.request(Method::GET, url).send().map_err(|_| {
            Failure::Transient(Error::Remote("GitHub HTTPS request failed".to_owned()))
        })?;
        self.requests += 1;
        self.update_rate(response.headers());
        let status = response.status();
        if status == StatusCode::UNAUTHORIZED && self.authenticated {
            return Err(Failure::Permanent(Error::Remote(format!(
                "GitHub rejected the token in {TOKEN_ENV} (HTTP 401)"
            ))));
        }
        if status.is_redirection() {
            return Err(Failure::Permanent(Error::Remote(
                "GitHub redirect refused".to_owned(),
            )));
        }
        if status == StatusCode::FORBIDDEN && self.rate_limit.remaining == Some(0) {
            return Err(Failure::Permanent(Error::RateLimited(0)));
        }
        if !status.is_success() {
            let retry_after = response.headers().contains_key("retry-after");
            let accepted = response
                .headers()
                .get("x-accepted-github-permissions")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let mut body = Vec::new();
            // The body only adds detail to the error: a read failure leaves it out.
            let _ = response.take(MAX_ERROR_BODY).read_to_end(&mut body);
            let description = describe_failure(status.as_u16(), accepted.as_deref(), &body);
            let error = if status == StatusCode::FORBIDDEN
                && !is_secondary_rate_limit(retry_after, &description)
            {
                Error::RemoteForbidden(description)
            } else {
                Error::Remote(description)
            };
            return Err(if status.is_server_error() {
                Failure::Transient(error)
            } else {
                Failure::Permanent(error)
            });
        }
        response.json().map_err(|_| {
            Failure::Permanent(Error::Json {
                context: "GitHub response".to_owned(),
            })
        })
    }
}

/// Most bytes of an error response body read to describe the failure.
const MAX_ERROR_BODY: u64 = 16 * 1024;
/// Most characters kept from each remote-supplied detail in an error.
const MAX_DETAIL_CHARS: usize = 200;

/// Keeps a remote-supplied string printable: control characters become
/// spaces and the result is cut to `MAX_DETAIL_CHARS`.
fn printable_detail(value: &str) -> String {
    value
        .trim()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_DETAIL_CHARS)
        .collect()
}

/// Describes a failed response with GitHub's `message` from the JSON body
/// and the permissions it would have accepted, when present, so that a 403
/// says why (missing permission, SSO, organization policy).
fn describe_failure(status: u16, accepted_permissions: Option<&str>, body: &[u8]) -> String {
    let mut description = format!("GitHub returned HTTP {status}");
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(Value::as_str)
                .map(printable_detail)
        });
    if let Some(message) = message.filter(|message| !message.is_empty()) {
        description.push_str(": ");
        description.push_str(&message);
    }
    if let Some(accepted) = accepted_permissions
        .map(printable_detail)
        .filter(|accepted| !accepted.is_empty())
    {
        description.push_str(" (token needs: ");
        description.push_str(&accepted);
        description.push(')');
    }
    description
}

/// Whether a 403 is GitHub's secondary rate limit, which is temporary and
/// says nothing about the token's permissions.
fn is_secondary_rate_limit(retry_after: bool, description: &str) -> bool {
    retry_after || description.to_ascii_lowercase().contains("rate limit")
}

impl GithubApi for GithubClient {
    fn get(&mut self, endpoint: &str) -> Result<Value> {
        if !endpoint.starts_with('/') || endpoint.starts_with("//") || endpoint.contains("://") {
            return Err(Error::Remote(
                "refused invalid internally generated GitHub endpoint".to_owned(),
            ));
        }
        let url = format!("https://{HOST}{endpoint}");
        with_retries(|| self.get_once(&url), std::thread::sleep)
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
    fn transient_failures_are_retried_with_backoff() {
        let mut attempts = 0;
        let mut delays = Vec::new();
        let result = with_retries(
            || {
                attempts += 1;
                if attempts <= MAX_RETRIES {
                    Err(Failure::Transient(Error::Remote("HTTP 500".to_owned())))
                } else {
                    Ok(attempts)
                }
            },
            |delay| delays.push(delay),
        );
        assert_eq!(result.unwrap(), MAX_RETRIES + 1);
        assert_eq!(delays, vec![Duration::from_secs(1), Duration::from_secs(2)]);
    }

    #[test]
    fn transient_failures_give_up_after_max_retries() {
        let mut attempts = 0;
        let result: Result<()> = with_retries(
            || {
                attempts += 1;
                Err(Failure::Transient(Error::Remote("HTTP 500".to_owned())))
            },
            |_| {},
        );
        assert!(matches!(result, Err(Error::Remote(_))));
        assert_eq!(attempts, MAX_RETRIES + 1);
    }

    #[test]
    fn permanent_failures_are_not_retried() {
        let mut attempts = 0;
        let result: Result<()> = with_retries(
            || {
                attempts += 1;
                Err(Failure::Permanent(Error::RemoteNotFound))
            },
            |_| panic!("must not sleep"),
        );
        assert!(matches!(result, Err(Error::RemoteNotFound)));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn failure_includes_message_and_accepted_permissions() {
        let body = br#"{"message":"Resource not accessible by personal access token","documentation_url":"https://docs.github.com"}"#;
        assert_eq!(
            describe_failure(403, Some("issues=read"), body),
            "GitHub returned HTTP 403: Resource not accessible by personal access token (token needs: issues=read)"
        );
    }

    #[test]
    fn failure_without_details_keeps_status_only() {
        assert_eq!(describe_failure(403, None, b""), "GitHub returned HTTP 403");
        assert_eq!(
            describe_failure(404, Some(" "), b"<html>not json</html>"),
            "GitHub returned HTTP 404"
        );
    }

    #[test]
    fn failure_details_are_printable_and_bounded() {
        let long = "x".repeat(1000);
        let body = format!(r#"{{"message":"line1\nline2\u001b[31m{long}"}}"#);
        let description = describe_failure(403, None, body.as_bytes());
        assert!(!description.chars().any(char::is_control));
        assert!(description.starts_with("GitHub returned HTTP 403: line1 line2 [31m"));
        assert!(description.len() <= "GitHub returned HTTP 403: ".len() + MAX_DETAIL_CHARS);
    }

    #[test]
    fn secondary_rate_limit_is_not_a_permission_failure() {
        assert!(is_secondary_rate_limit(true, "GitHub returned HTTP 403"));
        assert!(is_secondary_rate_limit(
            false,
            "GitHub returned HTTP 403: You have exceeded a secondary rate limit."
        ));
        assert!(!is_secondary_rate_limit(
            false,
            "GitHub returned HTTP 403: Resource not accessible by personal access token"
        ));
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
