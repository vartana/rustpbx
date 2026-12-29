use axum::{
    Extension, Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use rustpbx::console::{
    ConsoleState,
    middleware::{AuthRequired, csrf_guard},
};
use rustpbx::proxy::server::SipServerInner;
use serde::Deserialize;
use serde_json::json;
use std::{io::ErrorKind, sync::Arc};
use tokio_util::io::ReaderStream;
use uuid::Uuid;

use crate::{
    PAGE, VoicemailAddon, greeting,
    store::{Mailbox, SECONDS_PER_RING, Settings},
};

pub fn pages(addon: VoicemailAddon) -> Router<Arc<ConsoleState>> {
    Router::new().route(PAGE, get(page)).layer(Extension(addon))
}

pub fn api(addon: VoicemailAddon) -> Router<Arc<ConsoleState>> {
    Router::new()
        .route(PAGE, get(list))
        .route(
            "/pilot-voicemail/{mailbox}/settings",
            axum::routing::put(update),
        )
        .route(
            "/pilot-voicemail/{mailbox}/messages/{id}",
            get(audio).delete(delete),
        )
        .route(
            "/pilot-voicemail/{mailbox}/greeting",
            get(preview_greeting)
                .put(set_greeting)
                .delete(reset_greeting)
                .layer(DefaultBodyLimit::max(greeting::MAX_BYTES)),
        )
        .route(
            "/pilot-voicemail/default/greeting",
            get(default_greeting)
                .put(set_default_greeting)
                .layer(DefaultBodyLimit::max(greeting::MAX_BYTES)),
        )
        .layer(axum::middleware::from_fn(csrf_guard))
        .layer(Extension(addon))
}

fn require_admin(auth: &AuthRequired) -> Result<(), StatusCode> {
    if auth.0.is_superuser {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

async fn page(
    auth: AuthRequired,
    State(console): State<Arc<ConsoleState>>,
    Extension(addon): Extension<VoicemailAddon>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let page = console.render_with_headers(
        "pilot_voicemail.html",
        json!({"nav_active": "Pilot Voicemail", "voicemail_api": console.api_url_for(PAGE)}),
        &headers,
    );
    Ok(([(header::CACHE_CONTROL, "no-store")], page).into_response())
}

async fn list(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let server = runtime.server.upgrade();
    let mut boxes = Vec::with_capacity(Mailbox::ALL.len());
    for mailbox in Mailbox::ALL {
        boxes.push(json!({
            "key": mailbox.key(),
            "title": mailbox.title(),
            "display_name": mailbox_display_name(server.as_deref(), mailbox).await,
            "settings": runtime.store.settings(mailbox).await,
            "custom_greeting": runtime.store.has_greeting(mailbox).await,
            "messages": runtime.store.messages(mailbox).await.map_err(internal)?,
        }));
    }
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "mailboxes": boxes, "seconds_per_ring": SECONDS_PER_RING,
            "group_extension": runtime.options.group_extension,
            "group_members": Mailbox::Group.members(),
        })),
    )
        .into_response())
}

pub(super) async fn mailbox_display_name(
    server: Option<&SipServerInner>,
    mailbox: Mailbox,
) -> Option<String> {
    if mailbox == Mailbox::Group {
        return None;
    }
    server?
        .user_backend
        .get_user(mailbox.key(), Some("localhost"), None)
        .await
        .ok()
        .flatten()
        .and_then(|user| user.display_name)
}

async fn update(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    Path(key): Path<String>,
    Json(settings): Json<Settings>,
) -> Result<StatusCode, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mailbox = Mailbox::from_key(&key).ok_or(StatusCode::NOT_FOUND)?;
    settings
        .validate()
        .map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    runtime
        .store
        .save(mailbox, settings)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn audio(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    Path((key, id)): Path<(String, Uuid)>,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mailbox = Mailbox::from_key(&key).ok_or(StatusCode::NOT_FOUND)?;
    wav_response(runtime.store.message(mailbox, id)).await
}

#[derive(Default, Deserialize)]
struct GreetingPreview {
    #[serde(default)]
    default: bool,
}

async fn preview_greeting(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    Path(key): Path<String>,
    Query(preview): Query<GreetingPreview>,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mailbox = Mailbox::from_key(&key).ok_or(StatusCode::NOT_FOUND)?;
    if !preview.default && runtime.store.has_greeting(mailbox).await {
        match wav_response(runtime.store.greeting(mailbox)).await {
            Err(StatusCode::NOT_FOUND) => {}
            result => return result,
        }
    }
    wav_response(runtime.greeting.clone().into()).await
}

async fn default_greeting(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
) -> Result<Response, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    wav_response(runtime.greeting.clone().into()).await
}

async fn set_default_greeting(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    bytes: Bytes,
) -> Result<StatusCode, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let audio = greeting::with_beep(&bytes).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    runtime
        .store
        .save_default_greeting(&audio)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn set_greeting(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    Path(key): Path<String>,
    bytes: Bytes,
) -> Result<StatusCode, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mailbox = Mailbox::from_key(&key).ok_or(StatusCode::NOT_FOUND)?;
    let audio = greeting::with_beep(&bytes).map_err(|_| StatusCode::UNPROCESSABLE_ENTITY)?;
    runtime
        .store
        .save_greeting(mailbox, &audio)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn reset_greeting(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    Path(key): Path<String>,
) -> Result<StatusCode, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mailbox = Mailbox::from_key(&key).ok_or(StatusCode::NOT_FOUND)?;
    runtime
        .store
        .reset_greeting(mailbox)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn wav_response(path: std::path::PathBuf) -> Result<Response, StatusCode> {
    let metadata = tokio::fs::symlink_metadata(&path)
        .await
        .map_err(file_error)?;
    if !metadata.file_type().is_file() {
        return Err(StatusCode::NOT_FOUND);
    }
    let file = tokio::fs::File::open(path).await.map_err(file_error)?;
    let length = file.metadata().await.map_err(internal)?.len();
    Ok((
        [
            (header::CONTENT_TYPE, "audio/wav".to_owned()),
            (header::CONTENT_LENGTH, length.to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

async fn delete(
    auth: AuthRequired,
    Extension(addon): Extension<VoicemailAddon>,
    Path((key, id)): Path<(String, Uuid)>,
) -> Result<StatusCode, StatusCode> {
    require_admin(&auth)?;
    let runtime = addon.current().ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let mailbox = Mailbox::from_key(&key).ok_or(StatusCode::NOT_FOUND)?;
    runtime
        .store
        .delete_message(mailbox, id)
        .await
        .map_err(internal)?;
    Ok(StatusCode::NO_CONTENT)
}

fn file_error(error: std::io::Error) -> StatusCode {
    if error.kind() == ErrorKind::NotFound {
        StatusCode::NOT_FOUND
    } else {
        internal(error)
    }
}

fn internal(error: impl std::fmt::Display) -> StatusCode {
    tracing::warn!(%error, "pilot voicemail inbox request failed");
    StatusCode::INTERNAL_SERVER_ERROR
}
