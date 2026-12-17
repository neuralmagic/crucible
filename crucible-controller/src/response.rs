//! The response types every HTTP handler answers with: the JSON body reader and writer, the one
//! error type, and the shorthand constructors for its statuses.

use axum::extract::{FromRequest, Request};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use std::future::Future;
use utoipa::ToSchema;

tokio::task_local! {
    static REQUEST_ID: String;
}

/// Run `future` with the request id the HTTP middleware minted, so every error and log line in
/// the request names the same value.
pub(crate) async fn with_request_id<F: Future>(request_id: String, future: F) -> F::Output {
    REQUEST_ID.scope(request_id, future).await
}

pub(crate) fn current_request_id() -> Option<String> {
    REQUEST_ID.try_with(Clone::clone).ok()
}

/// JSON request bodies and responses. Decoding goes through `serde_json::Value`, which is the
/// only reader that carries the engine's arbitrary-precision numbers through tagged enums and
/// flattened structs; a body that parses but does not fit the type is a 422 like `axum::Json`.
pub(crate) struct Json<T>(pub(crate) T);

impl<S: Send + Sync, T: serde::de::DeserializeOwned> FromRequest<S> for Json<T> {
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let axum::Json(value) = axum::Json::<serde_json::Value>::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        serde_json::from_value(value).map(Json).map_err(|e| {
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(ErrorBody::new(format!("invalid request body: {e}"))),
            )
                .into_response()
        })
    }
}

impl<T: Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> Response {
        axum::Json(self.0).into_response()
    }
}

/// One rejected param value, addressed by the form field the launcher typed it into. The launch
/// endpoint answers 422 with a list of these; the SPA form pins them to their inputs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct FieldError {
    /// The param name, or empty when the schema rejected the object as a whole.
    pub field: String,
    pub message: String,
}

/// The one error a handler answers with. Every variant is a status; the body is the same
/// `{"error": …}` the routes have always sent, the field list for a refused form, the rule for a
/// policy denial, and a fixed message for a failure nobody planned for.
#[derive(Debug)]
pub enum ApiError {
    BadRequest(String),
    NotFound(String),
    Forbidden(String),
    Conflict(String),
    Unprocessable(String),
    /// A 422 naming the form inputs that were refused and why.
    Invalid {
        error: String,
        fields: Vec<FieldError>,
    },
    Unavailable(String),
    BadGateway(String),
    /// A policy denial (RFC-0003): who was refused, the action, and the decision that refused it.
    Denied {
        who: String,
        action: crate::authz::action::Action,
        decision: crate::authz::decision::Decision,
    },
    /// Something unplanned went wrong: a 500 that logs the error chain under the request's id and
    /// answers with it, naming none of the chain.
    Internal(anyhow::Error),
}

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    /// A 422 with the schema-refusal headline and the refused fields.
    pub(crate) fn invalid_fields(fields: Vec<FieldError>) -> Self {
        ApiError::Invalid {
            error: "the supplied parameters do not satisfy the playbook's schema".to_string(),
            fields,
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ApiError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::Unprocessable(m) => (StatusCode::UNPROCESSABLE_ENTITY, m),
            ApiError::Invalid { error, fields } => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(ValidationErrorBody { error, fields }),
                )
                    .into_response();
            }
            ApiError::Unavailable(m) => (StatusCode::SERVICE_UNAVAILABLE, m),
            ApiError::BadGateway(m) => (StatusCode::BAD_GATEWAY, m),
            ApiError::Denied {
                who,
                action,
                decision,
            } => {
                return (
                    StatusCode::FORBIDDEN,
                    Json(crate::authz::decision::DenialBody {
                        error: format!("{who} may not {action} ({})", decision.reason()),
                        rule: decision.reason(),
                    }),
                )
                    .into_response();
            }
            ApiError::Internal(e) => {
                let request_id =
                    current_request_id().unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
                tracing::error!(
                    request_id = %request_id,
                    error = format!("{e:#}"),
                    "request failed"
                );
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("internal error (request id {request_id}; see the controller log)"),
                )
            }
        };
        (status, Json(ErrorBody::new(message))).into_response()
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(err: anyhow::Error) -> Self {
        ApiError::Internal(err)
    }
}

impl From<sqlx::Error> for ApiError {
    fn from(err: sqlx::Error) -> Self {
        ApiError::Internal(err.into())
    }
}

impl From<std::io::Error> for ApiError {
    fn from(err: std::io::Error) -> Self {
        ApiError::Internal(err.into())
    }
}

impl From<tower_sessions::session::Error> for ApiError {
    fn from(err: tower_sessions::session::Error) -> Self {
        ApiError::Internal(err.into())
    }
}

/// The field-level rejection body: which form inputs the pack's schema refused, and why.
#[derive(Debug, Serialize, ToSchema)]
pub struct ValidationErrorBody {
    pub error: String,
    pub fields: Vec<FieldError>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ErrorBody {
    pub(crate) error: String,
}

impl ErrorBody {
    pub(crate) fn new(error: impl Into<String>) -> Self {
        ErrorBody {
            error: error.into(),
        }
    }
}

pub(crate) fn not_found(msg: impl Into<String>) -> Response {
    ApiError::NotFound(msg.into()).into_response()
}

pub(crate) fn forbidden(msg: impl Into<String>) -> Response {
    ApiError::Forbidden(msg.into()).into_response()
}

pub(crate) fn conflict(msg: impl Into<String>) -> Response {
    ApiError::Conflict(msg.into()).into_response()
}

pub(crate) fn bad_gateway(msg: impl Into<String>) -> Response {
    ApiError::BadGateway(msg.into()).into_response()
}

pub(crate) fn unavailable(msg: impl Into<String>) -> Response {
    ApiError::Unavailable(msg.into()).into_response()
}

/// A refusal of what the caller sent, in the same shape as [`not_found`].
pub(crate) fn bad_request(msg: impl Into<String>) -> Response {
    ApiError::BadRequest(msg.into()).into_response()
}

pub(crate) fn unprocessable(msg: impl Into<String>) -> Response {
    ApiError::Unprocessable(msg.into()).into_response()
}

pub(crate) fn invalid_fields(fields: Vec<FieldError>) -> Response {
    ApiError::invalid_fields(fields).into_response()
}

/// A 422 with its own headline. The field list carries the detail either way; the headline names
/// which of the two refusals this is, since a deployment that cannot dispatch a backend has
/// nothing to do with the parameters the launcher supplied.
pub(crate) fn refused(error: &str, fields: Vec<FieldError>) -> Response {
    ApiError::Invalid {
        error: error.to_string(),
        fields,
    }
    .into_response()
}

#[cfg(test)]
mod tests {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    use tracing_subscriber::layer::SubscriberExt as _;

    use crate::response::ApiError;

    #[derive(Clone, Default)]
    struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for Log {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn an_internal_error_answers_its_request_id_and_logs_its_chain() {
        let log = Log::default();
        let writer = log.clone();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry().with(
                tracing_subscriber::fmt::layer()
                    .with_writer(move || writer.clone())
                    .with_ansi(false),
            ),
        );
        let _makes_interest_per_dispatcher = tracing::Dispatch::new(tracing_subscriber::registry());

        let cause = anyhow::Error::new(std::io::Error::other("connection reset by peer"))
            .context("listing the api keys");
        let response = tracing::dispatcher::with_default(&dispatch, || {
            ApiError::Internal(cause).into_response()
        });

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/json"
        );
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = body["error"].as_str().unwrap();
        let request_id = message
            .strip_prefix("internal error (request id ")
            .and_then(|rest| rest.strip_suffix("; see the controller log)"))
            .unwrap();
        assert!(!request_id.is_empty());

        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("ERROR"), "{logged}");
        assert!(logged.contains("request failed"), "{logged}");
        assert!(logged.contains(request_id), "{logged}");
        assert!(
            logged.contains("listing the api keys: connection reset by peer"),
            "{logged}"
        );
    }

    #[tokio::test]
    async fn an_internal_error_uses_the_request_scoped_id() {
        let response = crate::response::with_request_id("req-scoped".to_string(), async {
            ApiError::Internal(anyhow::Error::new(std::io::Error::other("boom"))).into_response()
        })
        .await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let message = body["error"].as_str().unwrap();
        assert!(message.contains("req-scoped"), "{message}");
    }
}
