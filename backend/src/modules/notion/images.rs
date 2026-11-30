use super::*;
use axum::{body::Bytes, http::header, response::IntoResponse, routing::post};
use image::{ImageFormat, ImageReader};
use std::io::Cursor;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_NOTE_BYTES: i64 = 32 * 1024 * 1024;

pub(super) fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/notion/{id}/images", post(upload))
        .route("/api/v1/notion/images/{id}", get(download))
        .layer(DefaultBodyLimit::max(MAX_BYTES))
}

fn image_type(bytes: &[u8]) -> Result<&'static str> {
    let invalid = || Error::bad("invalid_note_image");
    let format = image::guess_format(bytes).map_err(|_| invalid())?;
    let media = match format {
        ImageFormat::Png => "image/png",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::WebP => "image/webp",
        ImageFormat::Gif => "image/gif",
        _ => return Err(invalid()),
    };
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|_| invalid())?;
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > 32_000_000 {
        return Err(invalid());
    }
    Ok(media)
}

async fn upload(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Result<(StatusCode, Json<serde_json::Value>)> {
    let page_id = id_from_path(&id)?;
    let media = image_type(&bytes)?;
    let mut tx = app.db.begin().await?;
    let exists = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM notion.pages WHERE owner_id=$1 AND id=$2 FOR UPDATE",
    )
    .bind(user.id)
    .bind(page_id)
    .fetch_optional(&mut *tx)
    .await?;
    if exists.is_none() {
        return Err(Error::denied());
    }
    let used: i64 = sqlx::query_scalar(
        "SELECT coalesce(sum(octet_length(content)), 0) FROM notion.images
         WHERE owner_id=$1 AND page_id=$2",
    )
    .bind(user.id)
    .bind(page_id)
    .fetch_one(&mut *tx)
    .await?;
    if used + bytes.len() as i64 > MAX_NOTE_BYTES {
        return Err(Error::bad("note_images_full"));
    }
    let image_id = Uuid::new_v4();
    sqlx::query("INSERT INTO notion.images VALUES ($1, $2, $3, $4, $5)")
        .bind(image_id)
        .bind(user.id)
        .bind(page_id)
        .bind(media)
        .bind(bytes.as_ref())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({
            "url": format!("/api/v1/notion/images/{image_id}"),
        })),
    ))
}

async fn download(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
) -> Result<impl IntoResponse> {
    let (media, bytes): (String, Vec<u8>) =
        sqlx::query_as("SELECT media_type, content FROM notion.images WHERE owner_id=$1 AND id=$2")
            .bind(user.id)
            .bind(id_from_path(&id)?)
            .fetch_optional(&app.db)
            .await?
            .ok_or_else(Error::denied)?;
    Ok((
        [
            (header::CONTENT_TYPE, media.as_str()),
            (header::CACHE_CONTROL, "private, no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        bytes,
    )
        .into_response())
}
