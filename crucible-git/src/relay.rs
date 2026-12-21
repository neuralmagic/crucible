//! One request to GitHub, from either entry point: the `/git` routes sandboxes reach with run
//! tokens, and the TLS listener the run's tasks reach as `github.com`. The run's token is lent only
//! to a request that carries none of its own or carries the placeholder, and only as far as
//! [`crate::policy`] allows. A task's request with a credential of its own is relayed with it,
//! untouched, and one with none that the policy does not lend the token to goes out anonymously:
//! `crucible-git` never narrows or widens what a task could do without it.
//!
//! ```text
//!   Authorization          policy   on refusal
//!   own credential         skipped  -
//!   placeholder            applied  403
//!   none, from a task      applied  relayed anonymously
//!   none, from a sandbox   applied  403
//! ```

use crate::allow::Allow;
use crate::github::GitHub;
use crate::metrics::Metrics;
use crate::policy::{self, Verdict};
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use crucible_mcp_auth::principal::Principal;
use futures_util::TryStreamExt;
use http_body_util::BodyExt;
use std::sync::Arc;
use std::time::Instant;
use tracing::Instrument as _;

/// The largest request body buffered for a decision (a GraphQL document).
const DECIDED_BODY_LIMIT: usize = 1024 * 1024;

/// The largest response buffered to learn what a request opened or advanced.
const READ_RESPONSE_LIMIT: usize = 8 * 1024 * 1024;

/// Request headers never forwarded: hop-by-hop, framing reqwest redoes, and the proxy's own.
const DROPPED_REQUEST: [HeaderName; 7] = [
    header::HOST,
    header::CONTENT_LENGTH,
    header::CONNECTION,
    header::PROXY_AUTHORIZATION,
    header::TRANSFER_ENCODING,
    header::TE,
    header::UPGRADE,
];

const DROPPED_RESPONSE: [HeaderName; 3] = [
    header::CONNECTION,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
];

/// Who sent the request.
pub enum Caller<'a> {
    /// A task in the loop container, through the TLS listener.
    Task,
    /// A sandbox, authenticated as the run through the `/git` routes; its token's scopes bound
    /// what it may borrow the run's token for.
    Run(&'a Principal),
}

pub struct Relay {
    pub gh: Arc<GitHub>,
    pub allow: Arc<Allow>,
    pub policy: policy::State,
    pub metrics: Option<Metrics>,
}

/// Whether `value` is the placeholder token, in any of the forms `gh` and git send it.
fn is_placeholder(value: &HeaderValue) -> bool {
    let placeholder = crucible_contract::git::PLACEHOLDER_TOKEN;
    let Ok(value) = value.to_str() else {
        return false;
    };
    let Some((scheme, credential)) = value.split_once(' ') else {
        return false;
    };
    match scheme.to_ascii_lowercase().as_str() {
        "token" | "bearer" => credential.trim() == placeholder,
        "basic" => base64::engine::general_purpose::STANDARD
            .decode(credential.trim())
            .ok()
            .and_then(|raw| String::from_utf8(raw).ok())
            .and_then(|pair| pair.split_once(':').map(|(_, p)| p == placeholder))
            .unwrap_or(false),
        _ => false,
    }
}

fn refuse(status: StatusCode, why: impl Into<String>) -> Response {
    let why = why.into();
    tracing::info!(%status, %why, "refused a GitHub call");
    (status, why).into_response()
}

fn surface_of(caller: &Caller<'_>, host: &str, graphql: bool) -> &'static str {
    match caller {
        Caller::Run(_) => "smart_http",
        Caller::Task if graphql => "mitm_graphql",
        Caller::Task if host == "github.com" => "mitm_git",
        Caller::Task => "mitm_rest",
    }
}

impl Relay {
    pub async fn relay(&self, host: &str, req: Request, caller: Caller<'_>) -> Response {
        let start = Instant::now();
        let (parts, body) = req.into_parts();
        let path = parts
            .uri
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());
        let presented = parts.headers.get(header::AUTHORIZATION);
        let own = matches!(caller, Caller::Task) && presented.is_some_and(|v| !is_placeholder(v));
        let anonymous = matches!(caller, Caller::Task) && presented.is_none();
        let graphql = !own && policy::needs_body(host, &parts.method, &path);
        let surface = surface_of(&caller, host, graphql);
        let span = tracing::info_span!(
            "git.relay",
            otel.name = %format!("git.relay {surface}"),
            otel.kind = "client",
            otel.status_code = tracing::field::Empty,
            surface,
            host,
            http.method = %parts.method,
            http.status_code = tracing::field::Empty,
            credential = tracing::field::Empty,
            outcome = tracing::field::Empty,
        );
        crate::telemetry::set_parent_from_env(&span);
        let recorded = span.clone();
        async move {
            let (decided_body, body) = match graphql {
                false => (None, Some(body)),
                true => match http_body_util::Limited::new(body, DECIDED_BODY_LIMIT)
                    .collect()
                    .await
                {
                    Ok(collected) => (Some(collected.to_bytes()), None),
                    Err(_) => {
                        recorded.record("outcome", "refused");
                        recorded.record("otel.status_code", "ERROR");
                        if let Some(m) = &self.metrics {
                            m.record_request(surface, "refused", start.elapsed().as_secs_f64());
                            m.record_refusal(surface, "body_too_large");
                        }
                        return refuse(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
                    }
                },
            };

            let mut upstream = self
                .gh
                .http
                .request(parts.method.clone(), format!("https://{host}{path}"))
                .headers(forwarded(&parts.headers, own));
            let mut lent = false;
            if !own {
                let verdict = policy::decide(
                    &self.policy,
                    &self.gh,
                    &self.allow,
                    host,
                    &parts.method,
                    &path,
                    decided_body.as_deref(),
                )
                .await;
                let token = match verdict {
                    Verdict::Allow { scope } => {
                        if let Caller::Run(principal) = caller
                            && !principal.missing_scopes(&[scope.to_string()]).is_empty()
                        {
                            recorded.record("outcome", "refused");
                            recorded.record("otel.status_code", "ERROR");
                            if let Some(m) = &self.metrics {
                                m.record_request(surface, "refused", start.elapsed().as_secs_f64());
                                m.record_refusal(surface, "scope");
                            }
                            return refuse(
                                StatusCode::FORBIDDEN,
                                format!("this call needs {scope}"),
                            );
                        }
                        match self.gh.token().await {
                            Ok(t) => Some(t),
                            Err(_) if anonymous => None,
                            Err(e) => {
                                recorded.record("outcome", "refused");
                                recorded.record("otel.status_code", "ERROR");
                                if let Some(m) = &self.metrics {
                                    m.record_request(
                                        surface,
                                        "refused",
                                        start.elapsed().as_secs_f64(),
                                    );
                                    m.record_refusal(surface, "token");
                                }
                                return refuse(e.status(), e.to_string());
                            }
                        }
                    }
                    Verdict::Deny(..) if anonymous => None,
                    Verdict::Deny(status, why) => {
                        recorded.record("outcome", "refused");
                        recorded.record("otel.status_code", "ERROR");
                        if let Some(m) = &self.metrics {
                            m.record_request(surface, "refused", start.elapsed().as_secs_f64());
                            m.record_refusal(surface, "policy");
                        }
                        return refuse(status, why);
                    }
                };
                if let Some(token) = token {
                    let auth = match host {
                        "github.com" => GitHub::basic(&token),
                        _ => format!("token {token}"),
                    };
                    upstream = upstream.header(header::AUTHORIZATION, auth);
                    lent = true;
                }
            }
            upstream = match (decided_body.clone(), body) {
                (Some(bytes), _) => upstream.body(bytes),
                (None, _) if parts.method == Method::GET || parts.method == Method::HEAD => {
                    upstream
                }
                (None, Some(body)) => {
                    upstream.body(reqwest::Body::wrap_stream(body.into_data_stream()))
                }
                (None, None) => upstream,
            };
            let resp = match upstream.send().await {
                Ok(r) => r,
                Err(e) => {
                    recorded.record("outcome", "upstream_error");
                    recorded.record("otel.status_code", "ERROR");
                    if let Some(m) = &self.metrics {
                        m.record_request(surface, "upstream_error", start.elapsed().as_secs_f64());
                    }
                    return refuse(StatusCode::BAD_GATEWAY, format!("reaching {host}: {e}"));
                }
            };
            let status = resp.status();
            let credential = match (own, lent) {
                (true, _) => "caller",
                (false, true) => "run",
                (false, false) => "none",
            };
            let outcome = if status.is_success() {
                "ok".to_string()
            } else {
                status.as_u16().to_string()
            };
            recorded.record("http.status_code", status.as_u16());
            recorded.record("credential", credential);
            recorded.record("outcome", outcome.as_str());
            if status.is_server_error() {
                recorded.record("otel.status_code", "ERROR");
            }
            if let Some(m) = &self.metrics {
                m.record_request(surface, &outcome, start.elapsed().as_secs_f64());
            }
            tracing::info!(
                %host,
                method = %parts.method,
                path = %path.split('?').next().unwrap_or(""),
                status = %status,
                credential,
                "relayed a GitHub call"
            );
            let mut out = Response::builder().status(status);
            for (name, value) in resp.headers() {
                if !DROPPED_RESPONSE.contains(name) {
                    out = out.header(name, value);
                }
            }
            if lent && policy::reads_response(host, &parts.method, &path) {
                let mut bytes = Vec::new();
                let mut stream = resp.bytes_stream();
                while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                    match chunk {
                        Ok(c) if bytes.len() + c.len() <= READ_RESPONSE_LIMIT => {
                            bytes.extend_from_slice(&c)
                        }
                        Ok(_) => {
                            return refuse(
                                StatusCode::BAD_GATEWAY,
                                format!("{host} answered too much"),
                            );
                        }
                        Err(e) => {
                            return refuse(StatusCode::BAD_GATEWAY, format!("reading {host}: {e}"));
                        }
                    }
                }
                policy::record_written(
                    &self.allow,
                    host,
                    &parts.method,
                    &path,
                    decided_body.as_deref(),
                    status,
                    &bytes,
                )
                .await;
                return out
                    .body(Body::from(bytes))
                    .unwrap_or_else(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
            }
            let stream = resp.bytes_stream().map_err(std::io::Error::other);
            out.body(Body::from_stream(stream))
                .unwrap_or_else(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
        }
        .instrument(span)
        .await
    }
}

/// The caller's headers as GitHub should see them: its own `Authorization` kept only when it is
/// relayed with its own credential.
fn forwarded(headers: &HeaderMap, own: bool) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in headers {
        let dropped = DROPPED_REQUEST.contains(name)
            || name.as_str().starts_with("proxy-")
            || (!own && name == header::AUTHORIZATION);
        if !dropped {
            out.append(name.clone(), value.clone());
        }
    }
    out
}
