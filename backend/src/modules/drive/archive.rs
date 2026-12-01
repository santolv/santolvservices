use crate::{
    App,
    auth::User,
    error::{Error, Result},
    files, storage,
};
use axum::{
    Json,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use sqlx::Row;
use std::{
    collections::HashSet,
    io::{Read, Seek, SeekFrom, Write},
};
use uuid::Uuid;

#[derive(Deserialize)]
pub struct Selection {
    nodes: Vec<Uuid>,
}

pub async fn download(
    State(app): State<App>,
    user: User,
    Json(selection): Json<Selection>,
) -> Result<Response> {
    if selection.nodes.is_empty() || selection.nodes.len() > 100 {
        return Err(Error::bad("select_1_to_100_nodes"));
    }
    let permit = app
        .transfers
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error(StatusCode::TOO_MANY_REQUESTS, "transfer_capacity"))?;
    let user_permit = app.user_transfers.acquire(user.id)?;
    let mut tx = app.db.begin().await?;
    let mut spaces = Vec::new();
    for id in &selection.nodes {
        spaces.push(
            files::access(&mut tx, *id, user.id, 1, false)
                .await?
                .space_id,
        );
    }
    spaces.sort();
    spaces.dedup();
    for space in &spaces {
        files::lock(&mut tx, *space).await?;
    }
    let rows=sqlx::query(
        "WITH RECURSIVE selected AS (SELECT id,parent_id,name,space_id FROM public.nodes WHERE id=ANY($1)),
        parents AS (SELECT id AS child,parent_id FROM selected UNION ALL
          SELECT p.child,n.parent_id FROM parents p JOIN public.nodes n ON n.id=p.parent_id),
        roots AS (SELECT s.* FROM selected s WHERE NOT EXISTS(
          SELECT 1 FROM parents p WHERE p.child=s.id AND p.parent_id=ANY($1))),
        tree AS (SELECT r.id,r.space_id,r.name::text AS path,0 AS depth FROM roots r UNION ALL
          SELECT n.id,n.space_id,t.path||'/'||n.name,t.depth+1 FROM public.nodes n JOIN tree t ON n.parent_id=t.id
          WHERE n.trashed_at IS NULL AND t.depth<128)
        SELECT t.id,t.path,t.depth,n.kind,n.current_version,s.storage_directory
          FROM tree t JOIN public.nodes n ON n.id=t.id JOIN public.spaces s ON s.id=t.space_id
          ORDER BY t.depth,t.path,t.id LIMIT 10001")
        .bind(&selection.nodes).fetch_all(&mut *tx).await?;
    if rows.len() > 10000 || rows.iter().any(|r| r.get::<i32, _>("depth") == 128) {
        return Err(Error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "archive_too_many_items",
        ));
    }
    let mut entries = Vec::with_capacity(rows.len());
    let mut total = 0u64;
    let mut names = HashSet::new();
    for row in rows {
        let id: Uuid = row.get("id");
        files::access(&mut tx, id, user.id, 1, false).await?;
        let path: String = row.get("path");
        if !names.insert(path.to_lowercase()) {
            return Err(Error::conflict("archive_duplicate_names"));
        }
        if row.get::<String, _>("kind") == "folder" {
            entries.push((path, None));
            continue;
        }
        let version: Uuid = row
            .get::<Option<Uuid>, _>("current_version")
            .ok_or_else(Error::denied)?;
        let object=sqlx::query("SELECT o.id,o.size,o.original_name FROM public.versions v JOIN public.objects o ON o.id=v.object_id WHERE v.id=$1 AND o.state='ready'")
            .bind(version).fetch_one(&mut *tx).await?;
        total = total.saturating_add(object.get::<i64, _>("size") as u64);
        if total > 1024 * 1024 * 1024 {
            return Err(Error(StatusCode::PAYLOAD_TOO_LARGE, "archive_too_large"));
        }
        let directory: String = row.get("storage_directory");
        let source = crate::workspace::content_path_tx(
            &mut tx,
            &app.root,
            &directory,
            object.get("id"),
            object.get("original_name"),
        )
        .await?;
        let file = storage::open_verified(&source).await?.into_std().await;
        entries.push((path, Some(file)));
    }
    storage::capacity(&app.root, total).await?;
    let file = tempfile::tempfile_in(app.root.join(".temporal"))?;
    tx.commit().await?;
    let file = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
        let mut archive = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut buffer = vec![0; 64 * 1024];
        for (path, source) in entries {
            if let Some(mut source) = source {
                archive
                    .start_file(path, options)
                    .map_err(std::io::Error::other)?;
                loop {
                    let len = source.read(&mut buffer)?;
                    if len == 0 {
                        break;
                    }
                    archive.write_all(&buffer[..len])?;
                }
            } else {
                archive
                    .add_directory(path, options)
                    .map_err(std::io::Error::other)?;
            }
        }
        let mut file = archive.finish().map_err(std::io::Error::other)?;
        file.seek(SeekFrom::Start(0))?;
        Ok(file)
    })
    .await
    .map_err(std::io::Error::other)??;
    let length = file.metadata()?.len();
    let stream = tokio_util::io::ReaderStream::new(tokio::fs::File::from_std(file));
    let stream = futures_util::stream::unfold(
        (stream, permit, user_permit),
        |(mut stream, permit, user_permit)| async move {
            use futures_util::StreamExt;
            stream
                .next()
                .await
                .map(|chunk| (chunk, (stream, permit, user_permit)))
        },
    );
    let mut headers = HeaderMap::new();
    headers.insert("content-type", "application/zip".parse().unwrap());
    headers.insert(
        "content-disposition",
        "attachment; filename=\"Archivos.zip\"".parse().unwrap(),
    );
    headers.insert("content-length", length.to_string().parse().unwrap());
    headers.insert("cache-control", "private, no-store".parse().unwrap());
    Ok((headers, Body::from_stream(stream)).into_response())
}
