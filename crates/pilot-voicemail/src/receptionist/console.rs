//! Console routes for the AI receptionist.
//!
//! Keep this module at the console boundary: policy owns the profile schema and
//! `Runtime::save` owns its semantic validation/speech synthesis.  The checks
//! here are deliberately limited to values that come from this console (route
//! targets and preview input), so an administrator cannot manufacture a route
//! to an extension or queue that is not currently published by the PBX.

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rustpbx::console::{
    ConsoleState,
    middleware::{AuthRequired, csrf_guard},
};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

use super::{PAGE, ReceptionistAddon, policy};
const MAX_PREVIEW_TEXT: usize = 2_000;

pub(super) fn pages(addon: ReceptionistAddon) -> Router<Arc<ConsoleState>> {
    Router::new().route(PAGE, get(page)).layer(Extension(addon))
}

pub(super) fn api(addon: ReceptionistAddon) -> Router<Arc<ConsoleState>> {
    Router::new()
        .route(PAGE, get(read).put(save))
        .route("/ai-receptionist/preview", post(preview))
        .layer(DefaultBodyLimit::max(128 * 1024))
        .layer(axum::middleware::from_fn(csrf_guard))
        .layer(Extension(addon))
}

fn require_admin(auth: &AuthRequired) -> Result<(), StatusCode> {
    auth.0
        .is_superuser
        .then_some(())
        .ok_or(StatusCode::FORBIDDEN)
}

async fn page(
    auth: AuthRequired,
    State(console): State<Arc<ConsoleState>>,
    Extension(addon): Extension<ReceptionistAddon>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let rendered = console.render_with_headers(
        "ai_receptionist.html",
        json!({
            "nav_active": "AI Receptionist",
            "receptionist_api": console.api_url_for(PAGE),
            "console_base_path": console.base_path(),
        }),
        &headers,
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], rendered).into_response())
}

async fn read(
    auth: AuthRequired,
    Extension(addon): Extension<ReceptionistAddon>,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let published = runtime.published();
    let destinations = runtime.destinations().await.map_err(internal)?;
    let voices = runtime.speech.voices().await;
    let voice_service_available = voices.is_ok();
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "profile": published.profile,
            "destinations": destinations,
            "voices": voices.unwrap_or_default(),
            "voice_service_available": voice_service_available,
        })),
    )
        .into_response())
}

async fn save(
    auth: AuthRequired,
    Extension(addon): Extension<ReceptionistAddon>,
    Json(profile): Json<policy::Profile>,
) -> Result<StatusCode, (StatusCode, Json<serde_json::Value>)> {
    require_admin(&auth).map_err(|status| (status, Json(json!({}))))?;
    let runtime = addon
        .current()
        .ok_or((StatusCode::SERVICE_UNAVAILABLE, Json(json!({}))))?;
    runtime.save(profile).await.map_err(|error| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"error": error.to_string()})),
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct Preview {
    voice_id: String,
    text: String,
}

async fn preview(
    auth: AuthRequired,
    Extension(addon): Extension<ReceptionistAddon>,
    Json(request): Json<Preview>,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    let voice_id = request.voice_id.trim();
    let text = request.text.trim();
    if voice_id.is_empty() || text.is_empty() || text.chars().count() > MAX_PREVIEW_TEXT {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let voices = runtime.speech.voices().await.map_err(internal)?;
    if !voices.iter().any(|voice| voice.id == voice_id) {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let audio = runtime
        .speech
        .synthesize(voice_id, text)
        .await
        .map_err(internal)?;
    Ok((
        [
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_TYPE, "audio/wav"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        audio,
    )
        .into_response())
}

fn internal(error: impl std::fmt::Display) -> StatusCode {
    tracing::warn!(%error, "AI receptionist console request failed");
    StatusCode::INTERNAL_SERVER_ERROR
}
