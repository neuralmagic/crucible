use anyhow::Result;
use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use crate::api::tests::{LAUNCH_WORKFLOW, app_with_admins, db_with, register_survey, send};

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn playbook_tags_are_shared_validated_and_protected_from_stale_writes(
    pool: PgPool,
) -> Result<()> {
    let (db, dir) = db_with(pool);
    let app = app_with_admins(db.clone(), vec!["wren".into()]);
    register_survey(&app, dir.path(), LAUNCH_WORKFLOW).await;
    let path = "/api/playbooks/survey/tags";
    let body = json!({"tags": [" GPU ", "team/platform", "gpu"], "expected_tags": []});
    let (status, bytes) = send(&app, "PUT", path, "wren", Some(body.clone())).await;
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?,
        json!({"tags": ["gpu", "team/platform"]})
    );
    let (_, bytes) = send(&app, "GET", "/api/playbooks", "wren", None).await;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?[0]["tags"],
        json!(["gpu", "team/platform"])
    );
    assert_eq!(
        send(&app, "PUT", path, "wren", Some(body)).await.0,
        StatusCode::CONFLICT
    );
    let bad = json!({"tags": ["two words"], "expected_tags": ["gpu", "team/platform"]});
    assert_eq!(
        send(&app, "PUT", path, "wren", Some(bad)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let too_many = json!({"tags": vec!["gpu"; 21], "expected_tags": ["gpu", "team/platform"]});
    assert_eq!(
        send(&app, "PUT", path, "wren", Some(too_many)).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let (status, bytes) = send(
        &app,
        "PUT",
        "/api/playbooks/survey/shares/user:reader",
        "wren",
        Some(json!({"role": "viewer"})),
    )
    .await;
    assert!(status.is_success(), "{bytes:?}");
    let (status, bytes) = send(&app, "GET", "/api/playbooks", "reader", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?[0]["tags"],
        json!(["gpu", "team/platform"])
    );
    let clear = json!({"tags": [], "expected_tags": ["gpu", "team/platform"]});
    assert_eq!(
        send(&app, "PUT", path, "reader", Some(clear.clone()))
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let denied = send(&app, "PUT", path, "outsider", Some(clear.clone()))
        .await
        .0;
    assert!(matches!(
        denied,
        StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
    ));
    let stored: Vec<String> = sqlx::query_scalar("SELECT tags FROM playbooks WHERE id = 'survey'")
        .fetch_one(db.pool())
        .await?;
    assert_eq!(stored, ["gpu", "team/platform"]);
    assert_eq!(
        send(&app, "PUT", path, "wren", Some(clear)).await.0,
        StatusCode::OK
    );
    let events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE key = 'playbook:survey' AND to_status = 'updated'",
    )
    .fetch_one(db.pool())
    .await?;
    assert!(events >= 2);
    Ok(())
}

#[sqlx::test(migrator = "crucible_controller::MIGRATOR")]
async fn draft_tags_follow_clones_and_retired_drafts_refuse_edits(pool: PgPool) -> Result<()> {
    let (db, _dir) = db_with(pool);
    let app = app_with_admins(db.clone(), vec!["wren".into()]);
    let (status, bytes) = send(
        &app,
        "POST",
        "/api/playbook-drafts",
        "wren",
        Some(json!({"id": "tagged", "description": "A pack with shared tags"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bytes:?}");
    let body = json!({"tags": ["validation"], "expected_tags": []});
    assert_eq!(
        send(
            &app,
            "PUT",
            "/api/playbook-drafts/tagged/tags",
            "wren",
            Some(body.clone())
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        send(
            &app,
            "PUT",
            "/api/playbook-drafts/tagged/tags",
            "wren",
            Some(body)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    let (status, bytes) = send(
        &app,
        "POST",
        "/api/playbook-drafts/tagged/clone",
        "wren",
        Some(json!({"id": "copied"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{bytes:?}");
    let (_, bytes) = send(&app, "GET", "/api/playbook-drafts", "wren", None).await;
    let drafts: serde_json::Value = serde_json::from_slice(&bytes)?;
    for draft in drafts.as_array().expect("drafts") {
        assert_eq!(draft["tags"], json!(["validation"]));
    }
    sqlx::query(
        "UPDATE playbook_drafts SET retired_at = '2026-12-12T00:00:00Z' WHERE id = 'tagged'",
    )
    .execute(db.pool())
    .await?;
    let clear = json!({"tags": [], "expected_tags": ["validation"]});
    assert_eq!(
        send(
            &app,
            "PUT",
            "/api/playbook-drafts/tagged/tags",
            "wren",
            Some(clear)
        )
        .await
        .0,
        StatusCode::CONFLICT
    );
    Ok(())
}
