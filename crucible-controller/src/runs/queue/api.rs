//! The run-facing read of a run's own time queued.

use crate::runs::queue::as_of;
use jiff::Timestamp;

/// The run-facing route: the run's own pod token reads its time queued, which its engine leaves
/// out of its wall-clock ceiling.
pub(crate) fn run_routes(db: crate::client::Db) -> axum::Router {
    axum::Router::new()
        .route("/api/runs/{run_id}/queue", axum::routing::get(get_queue))
        .layer(axum::middleware::from_fn_with_state(
            db.clone(),
            crate::decisions::api::require_run_token,
        ))
        .with_state(db)
}

async fn get_queue(
    axum::Extension(grant): axum::Extension<crate::runs::pod_token::Grant>,
    axum::extract::State(db): axum::extract::State<crate::client::Db>,
    axum::extract::Path(run_id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !grant.may_write_run(&run_id) {
        return (
            axum::http::StatusCode::FORBIDDEN,
            axum::Json(crate::response::ErrorBody::new(
                "this pod token reads only its own run's time queued",
            )),
        )
            .into_response();
    }
    match as_of(db.pool(), &run_id, Timestamp::now()).await {
        Ok(queued) => {
            let queued = queued.unwrap_or_default();
            axum::Json(crucible_contract::queue::RunQueue {
                queued_secs: queued.secs as f64,
                waiting: queued.waiting,
            })
            .into_response()
        }
        Err(e) => crate::response::ApiError::from(e).into_response(),
    }
}
