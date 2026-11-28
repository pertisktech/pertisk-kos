//! List published releases and fetch one specific version onto this host.

use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

use crate::auth::audit;
use crate::error::{ApiResult, AppError};
use crate::rbac::require_mutate;
use crate::release_fetch::{self, FetchBody, FetchStatus, ReleaseInfo};
use crate::routes::CurrentUser;
use crate::state::AppState;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/releases", get(list))
        .route("/releases/fetch", get(fetch_status).post(fetch))
}

#[derive(Serialize)]
struct ReleaseList {
    repo: String,
    releases: Vec<ReleaseInfo>,
}

async fn list(
    State(state): State<AppState>,
    CurrentUser(_): CurrentUser,
) -> ApiResult<Json<ReleaseList>> {
    let (repo, releases) = release_fetch::list_releases(&state.inner.http)
        .await
        .map_err(|e| AppError::bad(e.to_string()))?;
    Ok(Json(ReleaseList { repo, releases }))
}

async fn fetch_status(CurrentUser(_): CurrentUser) -> Json<FetchStatus> {
    Json(release_fetch::status())
}

async fn fetch(
    State(state): State<AppState>,
    CurrentUser(user): CurrentUser,
    Json(body): Json<FetchBody>,
) -> ApiResult<Json<FetchStatus>> {
    require_mutate(&user)?;
    let version = body.version.clone();
    let status = release_fetch::start(state.clone(), body.into_request())?;
    audit(
        state.pool(),
        Some(&user.id),
        "release.fetch",
        None,
        Some(&version),
    )
    .await;
    Ok(Json(status))
}
