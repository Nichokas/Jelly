use crate::{ApiError, ApiResult, App, diagnostics::Admin};
use axum::{Extension, Router, http::StatusCode, routing::post};
use tokio::sync::watch;

#[derive(Clone, Copy, PartialEq)]
pub enum Action {
    Run,
    Shutdown,
    Restart,
}

pub fn routes(control: watch::Sender<Action>) -> Router<App> {
    Router::new()
        .route(
            "/System/Shutdown",
            post(request).layer(Extension(Action::Shutdown)),
        )
        .route(
            "/System/Restart",
            post(request).layer(Extension(Action::Restart)),
        )
        .layer(Extension(control))
}

async fn request(
    _: Admin,
    Extension(action): Extension<Action>,
    Extension(control): Extension<watch::Sender<Action>>,
) -> ApiResult<StatusCode> {
    if !cfg!(unix) && action == Action::Restart {
        return Err(ApiError(StatusCode::NOT_IMPLEMENTED));
    }
    if !control.send_if_modified(|state| {
        if *state != Action::Run {
            return false;
        }
        *state = action;
        true
    }) {
        return Err(ApiError(StatusCode::CONFLICT));
    }
    Ok(StatusCode::NO_CONTENT)
}
