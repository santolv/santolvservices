use crate::{
    App,
    auth::User,
    core::manager::Service,
    error::{Error, Result},
};
use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, QueryRejection},
    },
    http::{HeaderMap, StatusCode},
    routing::get,
};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::record_support::*;
mod images;
#[cfg(test)]
mod tests;
pub const SERVICE: Service = Service {
    id: "notion",
    schema: "notion",
    page: "/notion",
    html: concat!(
        include_str!("../../../../frontend/notion/index.html"),
        "<script>",
        include_str!("../../../../frontend/notion/markdown.js"),
        "</script><script>",
        include_str!("../../../../frontend/notion/editor.js"),
        "</script></body></html>"
    ),
    uses_file_store: false,
    requires: None,
    worker: |_, _| Box::pin(async {}),
    routes,
};
fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/notion", get(list_notes).post(create_note))
        .route("/api/v1/notion/{id}/parent", axum::routing::put(move_note))
        .route(
            "/api/v1/notion/{id}",
            get(get_note).put(update_note).delete(delete_note),
        )
        .layer(DefaultBodyLimit::max(640 * 1024))
        .merge(images::routes())
}
#[derive(FromRow, Deserialize, Serialize)]
struct NotionPage {
    source_note_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    id: Uuid,
    title: String,
    content: String,
    #[serde(with = "time::serde::rfc3339::option")]
    archived_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewNote {
    parent_id: Option<Uuid>,
    title: String,
    content: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditNote {
    title: String,
    content: String,
    archived: bool,
    #[serde(default, with = "time::serde::rfc3339::option")]
    revision: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct RevisionQuery {
    revision: Option<String>,
}

#[derive(Deserialize)]
struct NotesQuery {
    #[serde(default)]
    summary: bool,
    #[serde(default)]
    archived: bool,
    #[serde(flatten)]
    list: ListQuery,
}

fn validate_content(content: &str) -> Result<()> {
    if content.chars().count() > 50_000 || content.contains('\0') {
        return Err(Error::bad("invalid_content"));
    }
    Ok(())
}

async fn list_notes(
    State(app): State<App>,
    user: User,
    query: std::result::Result<Query<NotesQuery>, QueryRejection>,
) -> Result<Json<Page<NotionPage>>> {
    let Query(query) = query.map_err(|_| Error::bad("invalid_query"))?;
    let options = query.list.options()?;
    let items = sqlx::query_as(
        "SELECT id, parent_id, source_note_id, title, CASE WHEN $7 THEN '' ELSE content END AS content,
                 archived_at, created_at, updated_at
         FROM notion.pages
         WHERE owner_id=$1 AND (archived_at IS NOT NULL)=$2
           AND ($3::text IS NULL OR title ILIKE $3 ESCAPE '!' OR content ILIKE $3 ESCAPE '!')
           AND ($4::timestamptz IS NULL OR (created_at, id) < ($4, $5))
         ORDER BY created_at DESC, id DESC LIMIT $6",
    )
    .bind(user.id)
    .bind(query.archived)
    .bind(options.pattern)
    .bind(options.before_time)
    .bind(options.before_id)
    .bind(options.limit + 1)
    .bind(query.summary)
    .fetch_all(&app.db)
    .await?;
    page(items, options.limit, |note: &NotionPage| {
        (note.created_at, note.id)
    })
}

async fn create_note(
    State(app): State<App>,
    user: User,
    headers: HeaderMap,
    input: std::result::Result<Json<NewNote>, JsonRejection>,
) -> Result<(StatusCode, Json<NotionPage>)> {
    let input = body(input)?;
    let title = validate_title(&input.title)?;
    validate_content(&input.content)?;
    let key = idempotency_key(&headers)?;
    let parent_text = input.parent_id.map(|id| id.to_string()).unwrap_or_default();
    let fingerprint = fingerprint("notion:create", &[title, &input.content, &parent_text]);
    let mut tx = app.db.begin().await?;
    if let Some(result) = idempotent_replay(&mut tx, user.id, &key, &fingerprint).await? {
        let note: NotionPage = serde_json::from_value(result).map_err(|_| Error::unavailable())?;
        tx.commit().await?;
        return Ok((StatusCode::CREATED, Json(note)));
    }
    let note = sqlx::query_as(
        "INSERT INTO notion.pages (id, owner_id, title, content, parent_id)
         SELECT $1, $2, $3, $4, $5
         WHERE $5::uuid IS NULL OR EXISTS (
             SELECT 1 FROM notion.pages WHERE owner_id=$2 AND id=$5 FOR KEY SHARE
         )
         RETURNING id, parent_id, source_note_id, title, content, archived_at, created_at, updated_at",
    )
    .bind(Uuid::new_v4())
    .bind(user.id)
    .bind(title)
    .bind(&input.content)
    .bind(input.parent_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(Error::denied)?;
    let result = serde_json::to_value(&note).map_err(|_| Error::unavailable())?;
    remember_idempotent(&mut tx, user.id, &key, &fingerprint, &result).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(note)))
}

async fn get_note(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
) -> Result<Json<NotionPage>> {
    let note = sqlx::query_as(
        "SELECT id, parent_id, source_note_id, title, content, archived_at, created_at, updated_at
         FROM notion.pages WHERE owner_id=$1 AND id=$2",
    )
    .bind(user.id)
    .bind(id_from_path(&id)?)
    .fetch_optional(&app.db)
    .await?
    .ok_or_else(Error::denied)?;
    Ok(Json(note))
}

async fn update_note(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
    input: std::result::Result<Json<EditNote>, JsonRejection>,
) -> Result<Json<NotionPage>> {
    let input = body(input)?;
    let title = validate_title(&input.title)?;
    validate_content(&input.content)?;
    let revision = required_revision(input.revision)?;
    let id = id_from_path(&id)?;
    let note = sqlx::query_as(
        "UPDATE notion.pages SET title=$3, content=$4,
           updated_at=greatest(statement_timestamp(), updated_at + interval '1 microsecond'),
           archived_at=CASE WHEN $5 THEN coalesce(archived_at, statement_timestamp()) END
         WHERE owner_id=$1 AND id=$2 AND updated_at=$6
         RETURNING id, parent_id, source_note_id, title, content, archived_at, created_at, updated_at",
    )
    .bind(user.id)
    .bind(id)
    .bind(title)
    .bind(input.content)
    .bind(input.archived)
    .bind(revision)
    .fetch_optional(&app.db)
    .await?;
    match note {
        Some(note) => Ok(Json(note)),
        None => Err(owned_or_conflict(
            &app.db,
            "SELECT EXISTS(SELECT 1 FROM notion.pages WHERE owner_id=$1 AND id=$2)",
            user.id,
            id,
            "note_conflict",
        )
        .await),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveNote {
    parent_id: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    revision: Option<OffsetDateTime>,
}

async fn move_note(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
    input: std::result::Result<Json<MoveNote>, JsonRejection>,
) -> Result<StatusCode> {
    let id = id_from_path(&id)?;
    let input = body(input)?;
    let parent = input.parent_id;
    let revision = required_revision(input.revision)?;
    let mut tx = app.db.begin().await?;
    // Serialize moves of the same tree so simultaneous moves cannot create a cycle.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('notion:' || $1::uuid::text, 0))")
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
    if let Some(parent) = parent {
        let locked = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM notion.pages WHERE owner_id=$1 AND id=$2 FOR KEY SHARE",
        )
        .bind(user.id)
        .bind(parent)
        .fetch_optional(&mut *tx)
        .await?;
        if locked.is_none() {
            return Err(Error::denied());
        }
        let cycle: bool = sqlx::query_scalar(
            "WITH RECURSIVE ancestors AS (
                SELECT id, parent_id FROM notion.pages WHERE owner_id=$1 AND id=$2
                UNION
                SELECT n.id, n.parent_id FROM notion.pages n
                JOIN ancestors a ON n.id=a.parent_id WHERE n.owner_id=$1
             )
             SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=$3)",
        )
        .bind(user.id)
        .bind(parent)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if cycle {
            return Err(Error::bad("note_cycle"));
        }
    }
    let moved = sqlx::query(
        "UPDATE notion.pages SET parent_id=$3,
           updated_at=greatest(statement_timestamp(), updated_at + interval '1 microsecond')
         WHERE owner_id=$1 AND id=$2 AND updated_at=$4",
    )
    .bind(user.id)
    .bind(id)
    .bind(parent)
    .bind(revision)
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() == 0 {
        let owned: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM notion.pages WHERE owner_id=$1 AND id=$2)",
        )
        .bind(user.id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        return Err(if owned {
            Error::conflict("note_conflict")
        } else {
            Error::denied()
        });
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_note(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
    query: std::result::Result<Query<RevisionQuery>, QueryRejection>,
) -> Result<StatusCode> {
    let Query(query) = query.map_err(|_| Error::bad("invalid_revision"))?;
    let revision = revision_query(query.revision.as_deref())?;
    let id = id_from_path(&id)?;
    let deleted =
        sqlx::query("DELETE FROM notion.pages WHERE owner_id=$1 AND id=$2 AND updated_at=$3")
            .bind(user.id)
            .bind(id)
            .bind(revision)
            .execute(&app.db)
            .await?;
    if deleted.rows_affected() == 0 {
        return Err(owned_or_conflict(
            &app.db,
            "SELECT EXISTS(SELECT 1 FROM notion.pages WHERE owner_id=$1 AND id=$2)",
            user.id,
            id,
            "note_conflict",
        )
        .await);
    }
    Ok(StatusCode::NO_CONTENT)
}
