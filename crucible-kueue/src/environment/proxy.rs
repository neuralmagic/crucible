//! Authenticated HTTP reverse proxy from `crucible-kueue` to a ready environment's guest
//! Kubernetes API server (`/environments/{name}/k8s/{*path}`).
//!
//! Callers authenticate with their normal `crucible-kueue` bearer token (run or person); the
//! guest's administrator kubeconfig never leaves the server. Writes require `kueue.submit`,
//! ownership of the environment, host Kueue admission (`LocalQueue/default`), and refuse any
//! mutation of the server's reserved `crucible-kueue-*` admission policies.

use crate::environment::{self, POLICY_PREFIX};
use crate::server::{Access, KueueMcp, ToolError};
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONTENT_ENCODING, CONTENT_TYPE, ETAG, IF_MATCH,
    IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED, USER_AGENT, WARNING,
};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use crucible_mcp_auth::access::{AccessCheck, AccessReview, allows};
use crucible_mcp_auth::principal::Principal;
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_REQUEST_BODY_BYTES: usize = 16 * 1024 * 1024;
const SCOPE_READ: &str = "kueue.read";
const SCOPE_SUBMIT: &str = "kueue.submit";
const ADMISSION_PREFIX: &str = "/apis/admissionregistration.k8s.io/";

/// Shared state for the guest Kubernetes API proxy routes.
#[derive(Clone)]
pub struct ProxyState {
    pub mcp: Arc<KueueMcp>,
    pub reviewer: Option<Arc<dyn AccessReview>>,
}

pub fn router(state: ProxyState) -> Router {
    Router::new()
        .route("/environments/{name}/k8s", any(proxy_default_root))
        .route("/environments/{name}/k8s/{*path}", any(proxy_default_path))
        .route(
            "/namespaces/{namespace}/environments/{name}/k8s",
            any(proxy_namespaced_root),
        )
        .route(
            "/namespaces/{namespace}/environments/{name}/k8s/{*path}",
            any(proxy_namespaced_path),
        )
        .with_state(state)
}

async fn proxy_default_root(
    State(state): State<ProxyState>,
    Path(name): Path<String>,
    req: Request,
) -> Response {
    handle(&state, None, name, String::new(), req).await
}

async fn proxy_default_path(
    State(state): State<ProxyState>,
    Path((name, path)): Path<(String, String)>,
    req: Request,
) -> Response {
    handle(&state, None, name, path, req).await
}

async fn proxy_namespaced_root(
    State(state): State<ProxyState>,
    Path((namespace, name)): Path<(String, String)>,
    req: Request,
) -> Response {
    handle(&state, Some(namespace), name, String::new(), req).await
}

async fn proxy_namespaced_path(
    State(state): State<ProxyState>,
    Path((namespace, name, path)): Path<(String, String, String)>,
    req: Request,
) -> Response {
    handle(&state, Some(namespace), name, path, req).await
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    let body = json!({
        "kind": "Status",
        "apiVersion": "v1",
        "status": "Failure",
        "message": message.into(),
        "code": status.as_u16(),
    });
    (
        status,
        [(CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn tool_error_response(err: ToolError) -> Response {
    let status = match err.status() {
        "not_found" => StatusCode::NOT_FOUND,
        "refused" => StatusCode::FORBIDDEN,
        "rejected" => StatusCode::UNPROCESSABLE_ENTITY,
        _ => StatusCode::BAD_GATEWAY,
    };
    json_error(status, err.to_string())
}

fn method_access(method: &Method) -> Option<(Access, &'static str, &'static str)> {
    match *method {
        Method::GET | Method::HEAD => Some((Access::Read, SCOPE_READ, "get")),
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE => {
            Some((Access::Write, SCOPE_SUBMIT, "update"))
        }
        _ => None,
    }
}

fn normalize_guest_path(path: &str) -> Result<String, &'static str> {
    let trimmed = path.trim_start_matches('/');
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err("path traversal is not allowed");
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        Ok("/".to_string())
    } else {
        Ok(format!("/{}", parts.join("/")))
    }
}

fn check_policy_guard(method: &Method, normalized_path: &str, body: &[u8]) -> Result<(), String> {
    if !normalized_path.starts_with(ADMISSION_PREFIX) {
        return Ok(());
    }
    let rest = &normalized_path[ADMISSION_PREFIX.len()..];
    let segments: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 3 && segments[2].starts_with(POLICY_PREFIX) {
        return Err(format!(
            "{} {} is this server's own guest policy and cannot be modified",
            segments[1], segments[2]
        ));
    }
    if *method == Method::DELETE && segments.len() == 2 {
        return Err(format!(
            "collection delete on {} is refused to protect this server's guest policies",
            segments[1]
        ));
    }
    if *method == Method::POST && segments.len() == 2 {
        let parsed: Value = serde_json::from_slice(body).map_err(|_| {
            "admissionregistration.k8s.io creates must be valid JSON to verify policy ownership"
                .to_string()
        })?;
        if let Some(name) = parsed.pointer("/metadata/name").and_then(Value::as_str)
            && name.starts_with(POLICY_PREFIX)
        {
            return Err(format!(
                "{} {name} is this server's own guest policy and cannot be created",
                segments[1]
            ));
        }
    }
    Ok(())
}

fn forward_request_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for name in [
        CONTENT_TYPE,
        ACCEPT,
        ACCEPT_ENCODING,
        USER_AGENT,
        IF_MATCH,
        IF_NONE_MATCH,
        IF_MODIFIED_SINCE,
    ] {
        if let Some(value) = src.get(&name) {
            dst.insert(name, value.clone());
        }
    }
}

fn forward_response_headers(src: &HeaderMap, dst: &mut HeaderMap) {
    for name in [
        CONTENT_TYPE,
        CONTENT_ENCODING,
        CACHE_CONTROL,
        ETAG,
        LAST_MODIFIED,
        WARNING,
    ] {
        if let Some(value) = src.get(&name) {
            dst.insert(name, value.clone());
        }
    }
    for (name, value) in src {
        let lower = name.as_str();
        if lower == "audit-id" || lower.starts_with("x-kubernetes-") {
            dst.insert(name.clone(), value.clone());
        }
    }
}

async fn handle(
    state: &ProxyState,
    namespace: Option<String>,
    name: String,
    raw_path: String,
    req: Request,
) -> Response {
    let (parts, body) = req.into_parts();
    let Some((access, required_scope, rbac_verb)) = method_access(&parts.method) else {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    };
    let normalized_path = match normalize_guest_path(&raw_path) {
        Ok(p) => p,
        Err(msg) => return json_error(StatusCode::BAD_REQUEST, msg),
    };
    let Some(principal) = parts.extensions.get::<Principal>() else {
        return json_error(StatusCode::UNAUTHORIZED, "missing authenticated caller");
    };
    if !principal.scopes.contains(required_scope) {
        return json_error(
            StatusCode::FORBIDDEN,
            format!("missing required scope {required_scope}"),
        );
    }
    let check_namespace = namespace
        .as_deref()
        .or(principal.namespace.as_deref())
        .unwrap_or_default()
        .to_string();
    if let Some(reviewer) = &state.reviewer {
        let check = AccessCheck {
            tool: "environment_k8s_proxy".to_string(),
            rule: format!("environment-{rbac_verb}"),
            message: if access == Access::Read {
                "you may not read this environment".to_string()
            } else {
                "you may not change this environment".to_string()
            },
            group: environment::GROUP.to_string(),
            resource: environment::PLURAL.to_string(),
            subresource: String::new(),
            verb: rbac_verb.to_string(),
            or_verbs: Vec::new(),
            namespace: check_namespace,
            name: name.clone(),
        };
        match allows(reviewer.as_ref(), principal, &check).await {
            Ok(true) => {}
            Ok(false) => return json_error(StatusCode::FORBIDDEN, check.message),
            Err(e) => {
                tracing::warn!(error = %e, "environment proxy access review failed");
                return json_error(StatusCode::FORBIDDEN, "access check could not be completed");
            }
        }
    }
    let body_bytes = match axum::body::to_bytes(body, MAX_REQUEST_BODY_BYTES).await {
        Ok(b) => b,
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds 16 MiB limit",
            );
        }
    };
    if access == Access::Write
        && let Err(reason) = check_policy_guard(&parts.method, &normalized_path, &body_bytes)
    {
        return json_error(StatusCode::FORBIDDEN, reason);
    }
    let caller = match state
        .mcp
        .resolve(&parts, namespace.as_deref(), Some(&name), access)
        .await
    {
        Ok(c) => c,
        Err(err) => return tool_error_response(err),
    };
    let Some(guest) = caller.guest else {
        return json_error(StatusCode::NOT_FOUND, "environment not available");
    };
    let upstream_uri = match parts.uri.query() {
        Some(q) => format!("{normalized_path}?{q}"),
        None => normalized_path,
    };
    let mut upstream_builder = http::Request::builder()
        .method(parts.method.clone())
        .uri(&upstream_uri);
    if let Some(headers) = upstream_builder.headers_mut() {
        forward_request_headers(&parts.headers, headers);
    }
    let upstream_req = match upstream_builder.body(kube::client::Body::from(body_bytes.to_vec())) {
        Ok(r) => r,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let upstream_resp = match guest.client.send(upstream_req).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(environment = %name, error = %e, "guest API proxy request failed");
            return json_error(StatusCode::BAD_GATEWAY, format!("guest API error: {e}"));
        }
    };
    let (resp_parts, resp_body) = upstream_resp.into_parts();
    let mut out = Response::builder().status(resp_parts.status);
    if let Some(headers) = out.headers_mut() {
        forward_response_headers(&resp_parts.headers, headers);
    }
    match out.body(Body::new(resp_body)) {
        Ok(resp) => resp,
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_paths_reject_traversal_and_normalize_slashes() {
        assert_eq!(normalize_guest_path("").unwrap(), "/");
        assert_eq!(normalize_guest_path("api/v1/pods").unwrap(), "/api/v1/pods");
        assert_eq!(
            normalize_guest_path("//apis/apps/v1/./deployments").unwrap(),
            "/apis/apps/v1/deployments"
        );
        assert!(normalize_guest_path("api/../secrets").is_err());
    }

    #[test]
    fn policy_guard_blocks_mutations_of_reserved_guest_policies() {
        assert!(
            check_policy_guard(
                &Method::DELETE,
                "/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicies/crucible-kueue-host-ids",
                b""
            )
            .is_err()
        );
        assert!(
            check_policy_guard(
                &Method::PATCH,
                "/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicybindings/crucible-kueue-host-ids",
                b"{}"
            )
            .is_err()
        );
        assert!(
            check_policy_guard(
                &Method::DELETE,
                "/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicies",
                b""
            )
            .is_err()
        );
        assert!(
            check_policy_guard(
                &Method::POST,
                "/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicies",
                br#"{"metadata":{"name":"crucible-kueue-evil"}}"#
            )
            .is_err()
        );
        assert!(
            check_policy_guard(
                &Method::POST,
                "/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicies",
                b"not-json"
            )
            .is_err()
        );
        assert!(
            check_policy_guard(
                &Method::POST,
                "/apis/admissionregistration.k8s.io/v1/mutatingadmissionpolicies",
                br#"{"metadata":{"name":"user-policy"}}"#
            )
            .is_ok()
        );
        assert!(
            check_policy_guard(
                &Method::DELETE,
                "/apis/apps/v1/namespaces/default/deployments/crucible-kueue-test",
                b""
            )
            .is_ok()
        );
    }
}
