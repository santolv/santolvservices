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
use serde::{Deserialize, Deserializer, Serialize};
use sqlx::FromRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::record_support::*;
pub const SERVICE: Service = Service {
    id: "tasks",
    schema: "tasks",
    page: "/tasks",
    html: include_str!("../../../../frontend/tasks/index.html"),
    uses_file_store: false,
    requires: None,
    worker: |_, _| Box::pin(async {}),
    routes,
};
fn routes() -> Router<App> {
    Router::new()
        .route("/api/v1/tasks", get(list_tasks).post(create_task))
        .route(
            "/api/v1/tasks/{id}",
            get(get_task).put(update_task).delete(delete_task),
        )
        .route(
            "/api/v1/notes-tasks/tasks",
            get(list_tasks).post(create_task),
        )
        .route(
            "/api/v1/notes-tasks/tasks/{id}",
            get(get_task).put(update_task).delete(delete_task),
        )
        .layer(DefaultBodyLimit::max(640 * 1024))
}
#[derive(FromRow, Deserialize, Serialize)]
struct Task {
    #[serde(with = "time::serde::rfc3339::option")]
    archived_at: Option<OffsetDateTime>,
    id: Uuid,
    title: String,
    status: String,
    priority: String,
    #[serde(with = "time::serde::rfc3339::option")]
    due_at: Option<OffsetDateTime>,
    note_id: Option<Uuid>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TaskStatus {
    #[default]
    Pending,
    InProgress,
    Done,
}

impl TaskStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Done => "done",
        }
    }
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Priority {
    Low,
    #[default]
    Normal,
    High,
}

impl Priority {
    fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewTask {
    title: String,
    #[serde(default)]
    status: TaskStatus,
    #[serde(default)]
    priority: Priority,
    due_at: Option<String>,
    note_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditTask {
    #[serde(default)]
    archived: Option<bool>,
    title: String,
    status: TaskStatus,
    priority: Priority,
    #[serde(deserialize_with = "nullable")]
    due_at: Option<String>,
    #[serde(deserialize_with = "nullable")]
    note_id: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    revision: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct RevisionQuery {
    revision: Option<String>,
}

fn nullable<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    value: D,
) -> std::result::Result<Option<T>, D::Error> {
    Option::deserialize(value)
}

#[derive(Deserialize)]
struct TasksQuery {
    #[serde(default)]
    archived: bool,
    status: Option<TaskStatus>,
    priority: Option<Priority>,
    note_id: Option<Uuid>,
    #[serde(flatten)]
    list: ListQuery,
}

fn due_at(value: Option<&str>) -> Result<Option<OffsetDateTime>> {
    value
        .map(|value| parse_date(value).ok_or_else(|| Error::bad("invalid_due_at")))
        .transpose()
}

async fn list_tasks(
    State(app): State<App>,
    user: User,
    query: std::result::Result<Query<TasksQuery>, QueryRejection>,
) -> Result<Json<Page<Task>>> {
    let Query(query) = query.map_err(|_| Error::bad("invalid_query"))?;
    let options = query.list.options()?;
    let items = sqlx::query_as(
        "SELECT id, title, status, priority, due_at, note_id, archived_at, created_at, updated_at
         FROM tasks.tasks
         WHERE owner_id=$1 AND ($2::text IS NULL OR status=$2)
           AND ($3::text IS NULL OR priority=$3)
           AND ($4::uuid IS NULL OR note_id=$4)
           AND ($5::text IS NULL OR title ILIKE $5 ESCAPE '!')
           AND ($6::timestamptz IS NULL OR (created_at, id) < ($6, $7))
         AND (archived_at IS NOT NULL)=$9
         ORDER BY created_at DESC, id DESC LIMIT $8",
    )
    .bind(user.id)
    .bind(query.status.map(TaskStatus::as_str))
    .bind(query.priority.map(Priority::as_str))
    .bind(query.note_id)
    .bind(options.pattern)
    .bind(options.before_time)
    .bind(options.before_id)
    .bind(options.limit + 1)
    .bind(query.archived)
    .fetch_all(&app.db)
    .await?;
    page(items, options.limit, |task: &Task| {
        (task.created_at, task.id)
    })
}

async fn create_task(
    State(app): State<App>,
    user: User,
    headers: HeaderMap,
    input: std::result::Result<Json<NewTask>, JsonRejection>,
) -> Result<(StatusCode, Json<Task>)> {
    let input = body(input)?;
    let title = validate_title(&input.title)?;
    let due_at = due_at(input.due_at.as_deref())?;
    let key = idempotency_key(&headers)?;
    let due_text = due_at
        .map(|value| {
            value
                .format(&time::format_description::well_known::Rfc3339)
                .map_err(|_| Error::unavailable())
        })
        .transpose()?
        .unwrap_or_default();
    let note_text = input.note_id.map(|id| id.to_string()).unwrap_or_default();
    let fingerprint = fingerprint(
        "tasks:create",
        &[
            title,
            input.status.as_str(),
            input.priority.as_str(),
            &due_text,
            &note_text,
        ],
    );
    let mut tx = app.db.begin().await?;
    if let Some(result) = idempotent_replay(&mut tx, user.id, &key, &fingerprint).await? {
        let task: Task = serde_json::from_value(result).map_err(|_| Error::unavailable())?;
        tx.commit().await?;
        return Ok((StatusCode::CREATED, Json(task)));
    }
    if let Some(note_id) = input.note_id {
        super::notes::require_link(&app, &user, note_id).await?;
    }
    let task = sqlx::query_as(
        "INSERT INTO tasks.tasks (owner_id, id, title, status, priority, due_at, note_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id, title, status, priority, due_at, note_id, archived_at, created_at, updated_at",
    )
    .bind(user.id)
    .bind(Uuid::new_v4())
    .bind(title)
    .bind(input.status.as_str())
    .bind(input.priority.as_str())
    .bind(due_at)
    .bind(input.note_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(Error::denied)?;
    let result = serde_json::to_value(&task).map_err(|_| Error::unavailable())?;
    remember_idempotent(&mut tx, user.id, &key, &fingerprint, &result).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(task)))
}

async fn get_task(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
) -> Result<Json<Task>> {
    let task = sqlx::query_as(
        "SELECT id, title, status, priority, due_at, note_id, archived_at, created_at, updated_at
         FROM tasks.tasks WHERE owner_id=$1 AND id=$2",
    )
    .bind(user.id)
    .bind(id_from_path(&id)?)
    .fetch_optional(&app.db)
    .await?
    .ok_or_else(Error::denied)?;
    Ok(Json(task))
}

async fn update_task(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
    input: std::result::Result<Json<EditTask>, JsonRejection>,
) -> Result<Json<Task>> {
    let input = body(input)?;
    let revision = required_revision(input.revision)?;
    let id = id_from_path(&id)?;
    if let Some(note_id) = input.note_id {
        let previous: Option<Option<Uuid>> =
            sqlx::query_scalar("SELECT note_id FROM tasks.tasks WHERE owner_id=$1 AND id=$2")
                .bind(user.id)
                .bind(id)
                .fetch_optional(&app.db)
                .await?;
        if previous != Some(Some(note_id)) {
            super::notes::require_link(&app, &user, note_id).await?;
        }
    }
    let task = sqlx::query_as(
        "UPDATE tasks.tasks SET title=$3, status=$4, priority=$5, due_at=$6,
           note_id=$7, updated_at=greatest(statement_timestamp(), updated_at + interval '1 microsecond'),
           archived_at=CASE WHEN $8::boolean IS NULL THEN archived_at WHEN $8 THEN COALESCE(archived_at,statement_timestamp()) ELSE NULL END
         WHERE owner_id=$1 AND id=$2 AND updated_at=$9
         RETURNING id, title, status, priority, due_at, note_id, archived_at, created_at, updated_at",
    )
    .bind(user.id)
    .bind(id)
    .bind(validate_title(&input.title)?)
    .bind(input.status.as_str())
    .bind(input.priority.as_str())
    .bind(due_at(input.due_at.as_deref())?)
    .bind(input.note_id)
    .bind(input.archived)
    .bind(revision)
    .fetch_optional(&app.db)
    .await?;
    match task {
        Some(task) => Ok(Json(task)),
        None => Err(owned_or_conflict(
            &app.db,
            "SELECT EXISTS(SELECT 1 FROM tasks.tasks WHERE owner_id=$1 AND id=$2)",
            user.id,
            id,
            "task_changed",
        )
        .await),
    }
}

async fn delete_task(
    State(app): State<App>,
    user: User,
    Path(id): Path<String>,
    query: std::result::Result<Query<RevisionQuery>, QueryRejection>,
) -> Result<StatusCode> {
    let Query(query) = query.map_err(|_| Error::bad("invalid_revision"))?;
    let revision = revision_query(query.revision.as_deref())?;
    let id = id_from_path(&id)?;
    let deleted =
        sqlx::query("DELETE FROM tasks.tasks WHERE owner_id=$1 AND id=$2 AND updated_at=$3")
            .bind(user.id)
            .bind(id)
            .bind(revision)
            .execute(&app.db)
            .await?;
    if deleted.rows_affected() == 0 {
        return Err(owned_or_conflict(
            &app.db,
            "SELECT EXISTS(SELECT 1 FROM tasks.tasks WHERE owner_id=$1 AND id=$2)",
            user.id,
            id,
            "task_changed",
        )
        .await);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn require_link(app: &App, user: &User, id: Uuid) -> Result<()> {
    crate::core::manager::require_access(&app.db, "tasks", user.id).await?;
    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tasks.tasks WHERE owner_id=$1 AND id=$2)")
            .bind(user.id)
            .bind(id)
            .fetch_one(&app.db)
            .await?;
    if !exists {
        return Err(Error::denied());
    }
    Ok(())
}
pub(super) async fn unlink_note(db: &mut sqlx::PgConnection, user: Uuid, note: Uuid) -> Result<()> {
    sqlx::query("UPDATE tasks.tasks SET note_id=NULL,updated_at=statement_timestamp() WHERE owner_id=$1 AND note_id=$2").bind(user).bind(note).execute(db).await?;
    Ok(())
}
