//! A session's images (see `media`): the list, each image, and an image
//! file on this machine opened from the session's terminal.

use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::json;

use super::{AppState, error, not_found};
use crate::media::{self, Found, Item, Kind};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/v0/sessions/{id}/media", get(list).post(open))
        .route("/v0/sessions/{id}/media/{name}", get(image))
}

async fn list(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if state.registry.info(&id).is_none() {
        return not_found();
    }
    let folder = state.registry.media_folder(&id);
    match tokio::task::spawn_blocking(move || media::list(&folder)).await {
        Ok(items) => Json(json!({ "media": items })).into_response(),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}

/// One image. Its name changes with its content, so it can be kept as long
/// as a client likes.
async fn image(
    State(state): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Response {
    if state.registry.info(&id).is_none() {
        return not_found();
    }
    let Some(media_type) = media::type_of_name(&name).filter(|_| media::valid_name(&name)) else {
        return error(StatusCode::NOT_FOUND, "no such image");
    };
    match tokio::fs::read(state.registry.media_folder(&id).join(&name)).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, media_type),
                (header::CACHE_CONTROL, "private, max-age=604800, immutable"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => error(StatusCode::NOT_FOUND, "no such image"),
    }
}

#[derive(Deserialize)]
struct OpenBody {
    /// As the terminal shows it: a full path, or one from `~/`.
    path: String,
}

/// Keep an image file on this machine with a session's images, so a client
/// can show a path from the session's terminal; answers with the image. An
/// image the session has already is answered with as it was kept.
async fn open(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<OpenBody>,
) -> Response {
    if state.registry.info(&id).is_none() {
        return not_found();
    }
    let source = body.path.trim().to_string();
    let path = crate::session::expand_home(&source);
    if !path.is_absolute() {
        return error(StatusCode::BAD_REQUEST, "give the image's full path");
    }
    let folder = state.registry.media_folder(&id);
    let opened = tokio::task::spawn_blocking(move || -> Result<Item, (StatusCode, String)> {
        let shown = path.display();
        let meta = std::fs::metadata(&path).map_err(|_| {
            (
                StatusCode::NOT_FOUND,
                format!("There's no file at {shown}."),
            )
        })?;
        if !meta.is_file() {
            return Err((StatusCode::BAD_REQUEST, format!("{shown} isn't a file.")));
        }
        if meta.len() > media::MAX_BYTES {
            return Err((
                StatusCode::PAYLOAD_TOO_LARGE,
                format!("{shown} is too big to show."),
            ));
        }
        let bytes = media::read_image(&path).ok_or_else(|| {
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                format!("{shown} isn't a PNG, JPEG, GIF or WebP image."),
            )
        })?;
        let image = Found {
            bytes,
            kind: Kind::Opened,
            source: Some(source),
            caption: None,
        };
        let failed = |err: anyhow::Error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{err:#}"));
        let now = crate::workspace::dates::now_millis();
        if let Some(item) = media::save(&folder, &image, None, now).map_err(failed)? {
            return Ok(item);
        }
        let name = media::name_for(&image, None);
        media::list(&folder)
            .into_iter()
            .find(|item| Some(&item.name) == name.as_ref())
            .ok_or_else(|| failed(anyhow::anyhow!("the image is kept but not listed")))
    })
    .await;
    match opened {
        Ok(Ok(item)) => Json(item).into_response(),
        Ok(Err((status, message))) => error(status, &message),
        Err(err) => error(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    }
}
