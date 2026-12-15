//! The controller that dispatched this pod, reached with its pod token.

use std::time::Duration;

use reqwest::blocking::{Client as BlockingClient, RequestBuilder, Response};
use serde::de::DeserializeOwned;

/// Default per-request timeout for controller RPCs.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// Return `name` from the process environment when set and non-empty.
pub fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// Coordinates for reaching the controller on behalf of a run pod: base URL (no trailing slash),
/// run id, and pod token.
#[derive(Clone)]
pub struct RunEndpoint {
    base: String,
    run: String,
    token: String,
}

impl std::fmt::Debug for RunEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunEndpoint")
            .field("base", &self.base)
            .field("run", &self.run)
            .finish_non_exhaustive()
    }
}

impl RunEndpoint {
    /// Present only when the controller injected its URL, the run's id, and the pod token.
    pub fn from_env() -> Option<Self> {
        Some(Self::new(
            non_empty_env(crucible_contract::ENV_CONTROLLER_URL)?,
            non_empty_env(crucible_contract::ENV_RUN_NAME)?,
            non_empty_env(crucible_contract::ENV_POD_TOKEN)?,
        ))
    }

    pub fn new(base: impl Into<String>, run: impl Into<String>, token: impl Into<String>) -> Self {
        Self {
            base: base.into().trim_end_matches('/').to_string(),
            run: run.into(),
            token: token.into(),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    pub fn run(&self) -> &str {
        &self.run
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// Build `<base><path>` where `path` starts with `/`.
    pub fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// Build `<base>/api/runs/<escaped-run><suffix>`.
    pub fn run_url(&self, suffix: &str) -> String {
        format!(
            "{}/api/runs/{}{suffix}",
            self.base,
            crucible_contract::artifact::path_segment(&self.run)
        )
    }

    pub fn blocking_client(self, timeout: Duration) -> Result<RunClient, reqwest::Error> {
        RunClient::new(self, timeout)
    }

    pub fn async_client(&self, timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
        reqwest::Client::builder().timeout(timeout).build()
    }
}

/// Blocking HTTP client bound to one [`RunEndpoint`]; every request carries the pod bearer token.
#[derive(Clone)]
pub struct RunClient {
    endpoint: RunEndpoint,
    client: BlockingClient,
}

impl std::fmt::Debug for RunClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunClient")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl RunClient {
    /// Present only when the run-pod env vars are set and the HTTP client builds.
    pub fn from_env(timeout: Duration) -> Option<Self> {
        RunEndpoint::from_env()?.blocking_client(timeout).ok()
    }

    pub fn new(endpoint: RunEndpoint, timeout: Duration) -> Result<Self, reqwest::Error> {
        let client = BlockingClient::builder().timeout(timeout).build()?;
        Ok(Self { endpoint, client })
    }

    pub fn endpoint(&self) -> &RunEndpoint {
        &self.endpoint
    }

    pub fn get(&self, url: impl reqwest::IntoUrl) -> RequestBuilder {
        self.client.get(url).bearer_auth(self.endpoint.token())
    }

    pub fn post(&self, url: impl reqwest::IntoUrl) -> RequestBuilder {
        self.client.post(url).bearer_auth(self.endpoint.token())
    }

    pub fn put(&self, url: impl reqwest::IntoUrl) -> RequestBuilder {
        self.client.put(url).bearer_auth(self.endpoint.token())
    }

    /// Return the response when 2xx, else a concise error naming the HTTP status and trimmed body.
    pub fn checked(resp: reqwest::Result<Response>) -> Result<Response, String> {
        let resp = resp.map_err(|e| e.to_string())?;
        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().unwrap_or_default();
        Err(format!("HTTP {status}: {}", body.trim()))
    }

    /// Check the response status and decode its JSON body, naming `what` on decode failure.
    pub fn json<T: DeserializeOwned>(
        resp: reqwest::Result<Response>,
        what: &str,
    ) -> Result<T, String> {
        Self::checked(resp)?
            .json()
            .map_err(|e| format!("decoding {what}: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use crate::controller::{DEFAULT_TIMEOUT, RunClient, RunEndpoint};

    #[test]
    fn debug_formatting_never_exposes_the_pod_token() {
        let secret = "crr_id_top_secret_token";
        let endpoint = RunEndpoint::new("http://controller:8080/", "run-1", secret);
        assert!(!format!("{endpoint:?}").contains(secret));
        let client = endpoint.blocking_client(DEFAULT_TIMEOUT).unwrap();
        assert!(!format!("{client:?}").contains(secret));
    }

    #[test]
    fn run_url_trims_trailing_slash_and_escapes_the_run_id() {
        let endpoint = RunEndpoint::new("http://controller:8080/", "playbook_x/a", "tok");
        assert_eq!(endpoint.base(), "http://controller:8080");
        assert_eq!(
            endpoint.run_url("/decisions"),
            "http://controller:8080/api/runs/playbook_x%2Fa/decisions"
        );
    }

    #[test]
    fn from_env_requires_controller_url_run_name_and_pod_token() {
        let _env = crate::test_support::env_lock();
        let vars = [
            crucible_contract::ENV_CONTROLLER_URL,
            crucible_contract::ENV_RUN_NAME,
            crucible_contract::ENV_POD_TOKEN,
        ];
        let set = |n: usize| {
            for (i, k) in vars.iter().enumerate() {
                if i < n {
                    unsafe { std::env::set_var(k, "x") };
                } else {
                    unsafe { std::env::remove_var(k) };
                }
            }
        };
        for n in 0..3 {
            set(n);
            assert!(RunEndpoint::from_env().is_none(), "{n} of 3 set");
        }
        set(3);
        let endpoint = RunEndpoint::from_env().expect("all three set");
        assert_eq!(endpoint.base(), "x");
        assert_eq!(endpoint.run(), "x");
        assert_eq!(endpoint.token(), "x");
        set(0);
    }

    #[test]
    fn client_sends_bearer_token_and_decodes_json() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut s, _) = listener.accept().expect("accept");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let head_end = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i;
                }
                let n = s.read(&mut chunk).expect("read");
                assert!(n > 0, "eof before headers");
                buf.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
            let body = r#"{"ok":true}"#;
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("write");
            head
        });
        let client = RunEndpoint::new(base, "run-1", "crr_tok")
            .blocking_client(DEFAULT_TIMEOUT)
            .expect("client");
        let parsed: serde_json::Value = RunClient::json(
            client.get(client.endpoint().run_url("/state")).send(),
            "the state",
        )
        .expect("json");
        assert_eq!(parsed, serde_json::json!({"ok": true}));
        let head = server.join().expect("server");
        assert!(
            head.starts_with("GET /api/runs/run-1/state HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(
            head.to_ascii_lowercase()
                .contains("authorization: bearer crr_tok"),
            "{head}"
        );
    }
}
