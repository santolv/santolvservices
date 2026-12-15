use crate::{
    App,
    auth::User,
    error::{Error, Result},
    files, storage,
};
use axum::{
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use image::ImageDecoder;
use sqlx::Row;
use std::{io::BufReader, time::Duration};
use uuid::Uuid;

// One decoder in the process, including when more than one app instance is constructed.
static PROCESSOR: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

const MAX_PIXELS: u64 = 32_000_000;
const MAX_ALLOC: u64 = 256 * 1024 * 1024;
const ENCODE_TIMEOUT: Duration = Duration::from_secs(30);

fn encode(source: impl std::io::BufRead + std::io::Seek) -> std::result::Result<Vec<u8>, String> {
    let mut reader = image::ImageReader::new(source)
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_ALLOC);
    limits.max_image_width = Some(32768);
    limits.max_image_height = Some(32768);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(|e| e.to_string())?;
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err("image_limits".into());
    }
    let orientation = decoder.orientation().map_err(|e| e.to_string())?;
    let mut image = image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    image.apply_orientation(orientation);
    let variant = |size: u32| -> std::result::Result<Vec<u8>, String> {
        let resized = if image.width().max(image.height()) > size {
            image.thumbnail(size, size)
        } else {
            image.clone()
        };
        let pixels = resized.to_rgba8();
        let mut output = Vec::new();
        // Encoding pixels alone deliberately excludes EXIF, XMP and GPS.
        image_webp::WebPEncoder::new(&mut output)
            .encode(
                &pixels,
                pixels.width(),
                pixels.height(),
                image_webp::ColorType::Rgba8,
            )
            .map_err(|e| e.to_string())?;
        Ok(output)
    };
    variant(1280)
}

pub async fn run(app: App) {
    loop {
        if let Err(error) = process(&app).await {
            tracing::warn!(code = error.1, "photo derivatives pass failed");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Decode and encode one original, waiting at most `timeout` for the blocking encode.
/// Any failure (invalid image, limits, open failure, panic, timeout) is an `Err`;
/// the caller dead-letters it so one poison image cannot block the queue forever.
async fn attempt_preview(path: &std::path::Path, timeout: Duration) -> Result<Vec<u8>> {
    let file = storage::open_verified(path).await?;
    if file.metadata().await?.len() > 256 * 1024 * 1024 {
        return Err(Error::bad("image_limits"));
    }
    let source = BufReader::new(file.into_std().await);
    // A timed-out blocking task cannot be cancelled and keeps running detached;
    // bounding the wait still frees this worker (and its tx-free path) to advance.
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(move || encode(source))).await {
        Ok(Ok(Ok(bytes))) => Ok(bytes),
        Ok(Ok(Err(_))) => Err(Error::bad("invalid_image")),
        Ok(Err(_)) | Err(_) => Err(Error::unavailable()),
    }
}

fn preview_outcome(result: Result<Vec<u8>>) -> (Option<Vec<u8>>, bool) {
    match result {
        Ok(preview) => (Some(preview), false),
        Err(_) => (None, true),
    }
}

async fn process(app: &App) -> Result<()> {
    let Some(_lease) = crate::core::manager::lease(&app.db, "photos").await? else {
        return Ok(());
    };
    let _permit = PROCESSOR
        .acquire()
        .await
        .map_err(|_| Error::unavailable())?;
    // Short claim transaction: lock the oldest pending job row and resolve the
    // physical path under the space lock, then commit before decoding. No
    // transaction or advisory lock is held across the encode below.
    let claimed = {
        let mut tx = app.db.begin().await?;
        let row = sqlx::query("SELECT n.id,n.space_id,n.current_version,v.object_id,o.original_name,s.storage_directory,o.size FROM nodes n JOIN derivative_jobs j ON j.node_id=n.id AND j.version_id=n.current_version JOIN versions v ON v.id=n.current_version JOIN objects o ON o.id=v.object_id JOIN spaces s ON s.id=n.space_id WHERE n.kind='file' AND n.trashed_at IS NULL AND s.deleted_at IS NULL AND o.state='ready' AND n.name ~* '[.](jpe?g|png|webp|gif|avif)$' AND NOT EXISTS(SELECT 1 FROM derivatives d WHERE d.node_id=n.id AND d.version_id=n.current_version) AND NOT EXISTS(SELECT 1 FROM workspace_jobs j WHERE j.node_id=n.id AND NOT j.audit) ORDER BY n.created_at LIMIT 1 FOR UPDATE OF j SKIP LOCKED")
            .fetch_optional(&mut *tx).await?;
        let Some(row) = row else {
            sqlx::query(
                "DELETE FROM derivative_jobs WHERE node_id IN (SELECT node_id FROM derivatives)",
            )
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(());
        };
        let id: Uuid = row.get("id");
        let space_id: Uuid = row.get("space_id");
        let version_id: Uuid = row.get("current_version");
        files::lock(&mut tx, space_id).await?;
        if files::node(&mut tx, id).await?.current_version != Some(version_id) {
            tx.commit().await?;
            return Ok(());
        }
        let path = crate::workspace::content_path_tx(
            &mut tx,
            &app.root,
            row.get("storage_directory"),
            row.get("object_id"),
            row.get("original_name"),
        )
        .await?;
        tx.commit().await?;
        (id, space_id, version_id, path)
    };
    let (id, space_id, version_id, path) = claimed;
    // Decode outside any transaction. Every failure dead-letters this version
    // (error=true) instead of being retried at the head of the queue.
    let (preview, error) = preview_outcome(attempt_preview(&path, ENCODE_TIMEOUT).await);
    // Short insert transaction: re-check the version under the space lock so a
    // stale result is dropped rather than stored for a replaced original.
    let mut tx = app.db.begin().await?;
    files::lock(&mut tx, space_id).await?;
    if files::node(&mut tx, id).await?.current_version == Some(version_id) {
        sqlx::query("INSERT INTO derivatives(node_id,version_id,preview,error) VALUES($1,$2,$3,$4) ON CONFLICT(node_id) DO UPDATE SET version_id=excluded.version_id,preview=excluded.preview,error=excluded.error")
            .bind(id).bind(version_id).bind(preview).bind(error).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM derivative_jobs WHERE node_id=$1 AND version_id=$2")
            .bind(id)
            .bind(version_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn get(
    State(app): State<App>,
    user: User,
    Path((id, size)): Path<(Uuid, u32)>,
    headers: HeaderMap,
) -> Result<Response> {
    if size != 1280 {
        return Err(Error::bad("invalid_image_size"));
    }
    let mut tx = app.db.begin().await?;
    let node = files::access(&mut tx, id, user.id, 1, false).await?;
    let row = sqlx::query(
        "SELECT preview AS content,error FROM derivatives WHERE node_id=$1 AND version_id=$2",
    )
    .bind(id)
    .bind(node.current_version)
    .fetch_optional(&mut *tx)
    .await?;
    let mut response = if let Some(row) = row {
        if row.get::<bool, _>("error") {
            return Err(Error::bad("invalid_image"));
        }
        let etag = format!(
            "\"{}-{size}\"",
            node.current_version.ok_or_else(Error::denied)?
        );
        let mut response =
            if headers.get("if-none-match").and_then(|v| v.to_str().ok()) == Some(&etag) {
                StatusCode::NOT_MODIFIED.into_response()
            } else {
                let bytes: Vec<u8> = row.get("content");
                Body::from(bytes).into_response()
            };
        response.headers_mut().insert("etag", etag.parse().unwrap());
        response
            .headers_mut()
            .insert("content-type", "image/webp".parse().unwrap());
        response
    } else {
        let mut response = StatusCode::ACCEPTED.into_response();
        response
            .headers_mut()
            .insert("retry-after", "2".parse().unwrap());
        response
    };
    response
        .headers_mut()
        .insert("cache-control", "private, no-cache".parse().unwrap());
    response
        .headers_mut()
        .insert("x-content-type-options", "nosniff".parse().unwrap());
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[test]
    fn variants_preserve_original_ratio_and_never_upscale() {
        for (width, height) in [(2000, 1000), (40, 80), (6000, 3000)] {
            let original = image::DynamicImage::new_rgb8(width, height);
            let mut source = Cursor::new(Vec::new());
            original
                .write_to(&mut source, image::ImageFormat::Png)
                .unwrap();
            let bytes = source.into_inner();
            let retained = bytes.clone();
            let preview = encode(Cursor::new(bytes)).unwrap();
            assert_eq!(&preview[0..4], b"RIFF");
            assert!(!preview.windows(4).any(|w| matches!(w, b"EXIF" | b"XMP ")));
            let result = image::load_from_memory(&preview).unwrap();
            assert!(result.width() <= width && result.height() <= height);
            assert!(result.width().max(result.height()) <= 1280);
            assert_eq!(result.width() * height, result.height() * width);
            assert_eq!(image::load_from_memory(&retained).unwrap().width(), width);
        }
        assert!(encode(Cursor::new(b"not an image")).is_err());
    }

    fn jpeg_with_dimensions(width: u16, height: u16) -> Vec<u8> {
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(64, 64)
            .write_to(&mut encoded, image::ImageFormat::Jpeg)
            .unwrap();
        let mut bytes = encoded.into_inner();
        let sof = bytes
            .windows(2)
            .position(|w| w == [0xFF, 0xC0])
            .expect("SOF0 marker");
        assert!(sof < 512);
        bytes[sof + 5..sof + 7].copy_from_slice(&height.to_be_bytes());
        bytes[sof + 7..sof + 9].copy_from_slice(&width.to_be_bytes());
        bytes
    }

    #[test]
    fn oversized_header_is_rejected_before_decoding() {
        // 40 Mpx declared in the header: rejected from the header alone.
        assert_eq!(
            encode(Cursor::new(jpeg_with_dimensions(10000, 4000))),
            Err("image_limits".into())
        );
        // Exactly 32 Mpx passes the pixel check (the decoder may still decode
        // the small body or fail on it, but never with the limits rejection).
        if let Err(error) = encode(Cursor::new(jpeg_with_dimensions(8000, 4000))) {
            assert_ne!(error, "image_limits");
        }
    }

    #[test]
    fn every_failure_is_dead_lettered() {
        assert_eq!(preview_outcome(Ok(vec![1, 2])), (Some(vec![1, 2]), false));
        for error in [
            Error::bad("invalid_image"),
            Error::bad("image_limits"),
            Error::unavailable(),
        ] {
            assert_eq!(preview_outcome(Err(error)), (None, true));
        }
    }

    #[tokio::test]
    async fn encode_timeout_dead_letters_instead_of_blocking() {
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(2000, 1000)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let path = std::env::temp_dir().join(format!("santolv-photos-{}.png", Uuid::new_v4()));
        std::fs::write(&path, encoded.into_inner()).unwrap();
        let timed_out = attempt_preview(&path, Duration::from_millis(1)).await;
        assert!(timed_out.is_err());
        assert_eq!(preview_outcome(timed_out), (None, true));
        assert!(attempt_preview(&path, ENCODE_TIMEOUT).await.is_ok());
        let _ = std::fs::remove_file(&path);
    }
}
