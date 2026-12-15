use crate::{App, error::Result, files, storage, uploads};
use axum::http::StatusCode;
use sqlx::Row;
use std::collections::HashSet;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

pub async fn run(s: App, service: &'static str) {
    tokio::join!(
        maintenance(s.clone(), service),
        finalization(s.clone(), service),
        crate::workspace::run(s, service)
    );
}
async fn finalization(s: App, service: &str) {
    loop {
        if let Err(e) = async {
            if let Some(_lease) = crate::core::manager::lease(&s.db, service).await? {
                finalize_requested(&s).await?;
            }
            Ok::<_, crate::error::Error>(())
        }
        .await
        {
            tracing::error!(code = e.1, "finalization pass failed");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
pub async fn finalize_requested(s: &App) -> Result<()> {
    let r=sqlx::query("SELECT id,user_id FROM uploads WHERE state='pending' AND complete_requested AND expires_at>now() ORDER BY expires_at LIMIT 1").fetch_optional(&s.db).await?;
    if let Some(r) = r {
        let id: Uuid = r.get("id");
        if let Err(e) = uploads::finish(s, id, r.get("user_id")).await {
            let retry = matches!(
                e.0,
                StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::INSUFFICIENT_STORAGE
            );
            sqlx::query("UPDATE uploads SET completion_error=$2,complete_requested=$3 WHERE id=$1 AND state='pending'").bind(id).bind(e.1).bind(retry).execute(&s.db).await?;
            tracing::warn!(upload=%id,code=e.1,"finalization pending or rejected");
        }
    }
    Ok(())
}
async fn maintenance(s: App, service: &str) {
    let mut cursor = Uuid::nil();
    let mut cancelled_cursor = Uuid::nil();
    let mut workspace_cursor = Uuid::nil();
    loop {
        let result = async {
            if let Some(_lease) = crate::core::manager::lease(&s.db, service).await? {
                prepare_workspaces(&s, &mut workspace_cursor).await?;
                tick(&s, &mut cursor, &mut cancelled_cursor).await?;
            }
            Ok::<_, crate::error::Error>(())
        }
        .await;
        if let Err(e) = result {
            tracing::error!(service, code = e.1, "maintenance pass failed");
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}
async fn prepare_workspaces(s: &App, cursor: &mut Uuid) -> Result<()> {
    let rows =
        sqlx::query("SELECT id,storage_directory FROM spaces WHERE id>$1 AND deleted_at IS NULL ORDER BY id LIMIT 100")
            .bind(*cursor)
            .fetch_all(&s.db)
            .await?;
    for row in &rows {
        storage::prepare_space(&s.root, row.get("storage_directory")).await?;
        *cursor = row.get("id");
    }
    if rows.len() < 100 {
        *cursor = Uuid::nil();
    }
    Ok(())
}
pub async fn tick(s: &App, cursor: &mut Uuid, cancelled_cursor: &mut Uuid) -> Result<()> {
    // Enqueue a bounded batch instead of walking a large organization in the HTTP request.
    let roots=sqlx::query("SELECT n.id,n.space_id FROM nodes n JOIN spaces s ON s.id=n.space_id WHERE s.deleted_at IS NOT NULL AND n.parent_id IS NULL AND NOT EXISTS(SELECT 1 FROM purge_jobs p WHERE p.node_id=n.id) ORDER BY n.id LIMIT 100").fetch_all(&s.db).await?;
    for row in roots {
        let mut tx = s.db.begin().await?;
        let space = row.get("space_id");
        let id = row.get("id");
        files::lock(&mut tx, space).await?;
        let exists=sqlx::query("UPDATE nodes SET trashed_at=COALESCE(trashed_at,now()),revision=revision+1 WHERE id=$1 AND NOT EXISTS(SELECT 1 FROM purge_jobs WHERE node_id=$1)").bind(id).execute(&mut *tx).await?;
        if exists.rows_affected() > 0 {
            crate::workspace::schedule(&mut tx, id, space).await?;
            sqlx::query("INSERT INTO purge_jobs(node_id) VALUES($1) ON CONFLICT DO NOTHING")
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    }
    let cancelled=sqlx::query("SELECT u.id,u.user_id FROM uploads u JOIN spaces s ON s.id=u.space_id WHERE s.deleted_at IS NOT NULL AND u.state IN ('pending','cancelled') ORDER BY u.id LIMIT 100").fetch_all(&s.db).await?;
    for row in cancelled {
        let id = row.get("id");
        uploads::cancel_upload(s, id, row.get("user_id")).await?;
        sqlx::query("DELETE FROM uploads WHERE id=$1 AND state='cancelled'")
            .bind(id)
            .execute(&s.db)
            .await?;
    }
    let expired=sqlx::query("SELECT id,user_id FROM uploads WHERE state='pending' AND expires_at<now() ORDER BY expires_at LIMIT 20").fetch_all(&s.db).await?;
    for r in expired {
        uploads::cancel_upload(s, r.get("id"), r.get("user_id")).await?;
    }
    let pending=sqlx::query("SELECT u.id,u.user_id,u.name AS original_name,s.storage_directory FROM uploads u JOIN spaces s ON s.id=u.space_id WHERE u.state='pending' AND u.received=u.size AND u.expires_at>now() ORDER BY u.expires_at LIMIT 20").fetch_all(&s.db).await?;
    for r in pending {
        let id: Uuid = r.get("id");
        let directory: &str = r.get("storage_directory");
        let name: &str = r.get("original_name");
        storage::relocate_legacy(&s.root, directory, id, name).await?;
        if tokio::fs::try_exists(storage::object(&s.root, directory, id, name)).await?
            && let Err(e) = uploads::finish(s, id, r.get("user_id")).await
        {
            tracing::warn!(upload=%id,code=e.1,"pending publication needs attention");
        }
    }
    // Cancellation commits before removing bytes; retry deletion if the process stopped between them.
    let cancelled = sqlx::query(
        "SELECT u.id,u.name AS original_name,s.storage_directory FROM uploads u JOIN spaces s ON s.id=u.space_id WHERE u.state='cancelled' AND u.id>$1 ORDER BY u.id LIMIT 100",
    )
    .bind(*cancelled_cursor)
    .fetch_all(&s.db)
    .await?;
    for row in &cancelled {
        let id: Uuid = row.get("id");
        let directory: &str = row.get("storage_directory");
        let name: &str = row.get("original_name");
        storage::relocate_legacy(&s.root, directory, id, name).await?;
        storage::remove(&storage::temp(&s.root, directory, id)).await?;
        storage::remove_object(&s.root, directory, id, name).await?;
        sqlx::query("DELETE FROM uploads WHERE id=$1 AND state='cancelled' AND expires_at<now()-interval '7 days'").bind(id).execute(&s.db).await?;
        *cancelled_cursor = id;
    }
    if cancelled.len() < 100 {
        *cancelled_cursor = Uuid::nil();
    }
    // Walk a batch of the oldest purge roots: a blocked root is logged and skipped, never
    // stopping the pass for the remaining roots.
    let candidates: Vec<Uuid> =
        sqlx::query_scalar("SELECT node_id FROM purge_jobs ORDER BY created_at,node_id LIMIT 20")
            .fetch_all(&s.db)
            .await?;
    for round in 0..100 {
        let mut progressed = false;
        for root in &candidates {
            match purge_leaf(s, *root).await {
                Ok(true) => progressed = true,
                Ok(false) => {
                    if round == 0 {
                        tracing::warn!(node=%root, "purge blocked; skipping to next root")
                    }
                }
                Err(error) => {
                    if round == 0 {
                        tracing::warn!(node=%root, code=error.1, "purge failed; skipping to next root")
                    }
                }
            }
        }
        if !progressed {
            break;
        }
    }
    garbage_collect(s).await?;
    let objects = sqlx::query(
        "SELECT o.id,o.space_id,o.size,o.sha256,o.state,o.original_name,s.storage_directory FROM objects o JOIN spaces s ON s.id=o.space_id WHERE o.state IN ('ready','missing') AND o.id>$1 AND NOT EXISTS(SELECT 1 FROM versions v JOIN nodes n ON n.current_version=v.id JOIN workspace_jobs j ON j.node_id=n.id WHERE v.object_id=o.id AND NOT j.audit) ORDER BY o.id LIMIT 100",
    )
    .bind(*cursor)
    .fetch_all(&s.db)
    .await?;
    for r in &objects {
        let id: Uuid = r.get("id");
        let size: i64 = r.get("size");
        let directory: &str = r.get("storage_directory");
        let name: &str = r.get("original_name");
        let mut tx = s.db.begin().await?;
        files::lock(&mut tx, r.get("space_id")).await?;
        let state: Option<String> = sqlx::query_scalar(
            "SELECT state FROM objects WHERE id=$1 AND state IN ('ready','missing')",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(state) = state else { continue };
        storage::relocate_legacy(&s.root, directory, id, name).await?;
        let path = crate::workspace::content_path_tx(&mut tx, &s.root, directory, id, name).await?;
        let valid = match tokio::fs::symlink_metadata(&path).await {
            Ok(m) => m.is_file() && !storage::unsafe_link(&m) && m.len() == size as u64,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e.into()),
        };
        if !valid {
            sqlx::query("UPDATE objects SET state='missing' WHERE id=$1 AND state='ready'")
                .bind(id)
                .execute(&mut *tx)
                .await?;
            tracing::error!(object=%id,"content missing or truncated; restore backup required");
        } else if state == "missing" {
            let (_, hash) = storage::checksum(&path).await?;
            if hash == r.get::<String, _>("sha256") {
                sqlx::query("UPDATE objects SET state='ready' WHERE id=$1 AND state='missing'")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
        tx.commit().await?;
        *cursor = id;
    }
    if objects.len() < 100 {
        *cursor = Uuid::nil();
    }
    sqlx::query("DELETE FROM uploads WHERE id IN(SELECT id FROM uploads WHERE state='ready' AND expires_at<now()-interval '7 days' LIMIT 100)").execute(&s.db).await?;
    crate::workspace::process(s, 100).await?;
    finish_deleted_spaces(s).await?;
    Ok(())
}
async fn finish_deleted_spaces(s: &App) -> Result<()> {
    let spaces=sqlx::query("SELECT id,storage_directory FROM spaces WHERE deleted_at IS NOT NULL AND NOT storage_removed ORDER BY id LIMIT 10").fetch_all(&s.db).await?;
    for row in spaces {
        let id = row.get("id");
        let mut tx = s.db.begin().await?;
        files::lock(&mut tx, id).await?;
        let pending:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM nodes WHERE space_id=$1) OR EXISTS(SELECT 1 FROM objects WHERE space_id=$1) OR EXISTS(SELECT 1 FROM uploads WHERE space_id=$1) OR EXISTS(SELECT 1 FROM workspace_entries WHERE space_id=$1) OR EXISTS(SELECT 1 FROM workspace_jobs WHERE space_id=$1)").bind(id).fetch_one(&mut *tx).await?;
        if pending {
            continue;
        }
        let directory: &str = row.get("storage_directory");
        // Validate the registered organization path and its ancestors before recursive removal.
        if directory != format!("organizaciones/{id}") {
            return Err(crate::error::Error::conflict("invalid_storage_directory"));
        }
        storage::prepare_space(&s.root, directory).await?;
        tokio::fs::remove_dir_all(s.root.join(directory)).await?;
        storage::sync_dir(&s.root.join("organizaciones")).await?;
        sqlx::query("UPDATE spaces SET storage_removed=true WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    Ok(())
}
async fn purge_leaf(s: &App, root: Uuid) -> Result<bool> {
    let mut tx = s.db.begin().await?;
    let root: Option<Uuid> = sqlx::query_scalar(
        "SELECT node_id FROM purge_jobs WHERE node_id=$1 FOR UPDATE SKIP LOCKED",
    )
    .bind(root)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(root) = root else { return Ok(false) };
    let n = files::node(&mut tx, root).await?;
    files::lock(&mut tx, n.space_id).await?;
    if files::workspace_ready(&mut tx, n.space_id).await.is_err() {
        return Ok(false);
    }
    if n.trashed_at.is_none() {
        sqlx::query("DELETE FROM purge_jobs WHERE node_id=$1")
            .bind(root)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        return Ok(true);
    }
    let leaf:Option<Uuid>=sqlx::query_scalar("WITH RECURSIVE tree AS (SELECT id FROM nodes WHERE id=$1 UNION ALL SELECT n.id FROM nodes n JOIN tree t ON n.parent_id=t.id) SELECT t.id FROM tree t WHERE NOT EXISTS(SELECT 1 FROM nodes c WHERE c.parent_id=t.id) AND NOT EXISTS(SELECT 1 FROM uploads u WHERE (u.node_id=t.id OR u.parent_id=t.id) AND u.state='pending') ORDER BY t.id LIMIT 1").bind(root).fetch_optional(&mut *tx).await?;
    if let Some(id) = leaf {
        crate::workspace::schedule(&mut tx, id, n.space_id).await?;
        sqlx::query("DELETE FROM uploads WHERE node_id=$1 OR parent_id=$1 OR result_node=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE nodes SET current_version=NULL WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE objects o SET state='deleting' WHERE o.id IN(SELECT object_id FROM versions WHERE node_id=$1) AND NOT EXISTS(SELECT 1 FROM versions v WHERE v.object_id=o.id AND v.node_id<>$1)")
            .bind(id).execute(&mut *tx).await?;
        sqlx::query("DELETE FROM versions WHERE node_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM grants WHERE node_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM purge_jobs WHERE node_id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM nodes WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if let Some(id) = leaf
        && let Err(e) = crate::workspace::sync_node(s, id).await
    {
        tracing::warn!(node=%id,code=e.1,"physical deletion deferred");
    }
    Ok(leaf.is_some())
}
async fn garbage_collect(s: &App) -> Result<()> {
    let objects=sqlx::query("SELECT o.id,o.space_id,o.original_name,s.storage_directory FROM objects o JOIN spaces s ON s.id=o.space_id WHERE o.state='deleting' OR (o.created_at<now()-interval '1 day' AND NOT EXISTS(SELECT 1 FROM versions v WHERE v.object_id=o.id)) ORDER BY o.id LIMIT 20").fetch_all(&s.db).await?;
    for row in objects {
        let id: Uuid = row.get("id");
        let space: Uuid = row.get("space_id");
        let mut tx = s.db.begin().await?;
        files::lock(&mut tx, space).await?;
        let changed=sqlx::query("UPDATE objects o SET state='deleting' WHERE id=$1 AND NOT EXISTS(SELECT 1 FROM versions v WHERE v.object_id=o.id)").bind(id).execute(&mut *tx).await?;
        tx.commit().await?;
        if changed.rows_affected() == 0 {
            continue;
        }
        let directory: &str = row.get("storage_directory");
        let name: &str = row.get("original_name");
        storage::relocate_legacy(&s.root, directory, id, name).await?;
        storage::remove_object(&s.root, directory, id, name).await?;
        let mut tx = s.db.begin().await?;
        files::lock(&mut tx, space).await?;
        let size: Option<i64> = sqlx::query_scalar(
            "DELETE FROM objects WHERE id=$1 AND state='deleting' RETURNING size",
        )
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(size) = size {
            sqlx::query("UPDATE spaces SET used_bytes=used_bytes-$1 WHERE id=$2")
                .bind(size)
                .bind(space)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    }
    if let Err(error) = garbage_collect_temporal(s).await {
        tracing::warn!(code = error.1, "temporal garbage collection deferred");
    }
    Ok(())
}

/// Conservative sweep of `.temporal/`: entries older than a day whose id (a node, upload or
/// object id, optionally suffixed with `.contenido`) is referenced by no journal, pending
/// upload or live version are removed. Anything referenced is always kept.
async fn garbage_collect_temporal(s: &App) -> Result<()> {
    let mut referenced: HashSet<String> = HashSet::new();
    for query in [
        "SELECT node_id FROM workspace_moves UNION SELECT node_id FROM workspace_publications UNION SELECT node_id FROM workspace_jobs",
        "SELECT id FROM uploads WHERE state='pending'",
        "SELECT object_id FROM versions",
        "SELECT id FROM objects WHERE state='ready'",
    ] {
        let ids: Vec<Uuid> = sqlx::query_scalar(query).fetch_all(&s.db).await?;
        referenced.extend(ids.iter().map(|id| id.to_string()));
    }
    let base = s.root.join(".temporal");
    let Ok(mut kinds) = tokio::fs::read_dir(&base).await else {
        return Ok(());
    };
    let cutoff = SystemTime::now() - Duration::from_secs(24 * 60 * 60);
    let mut removed = 0usize;
    while let Some(kind) = kinds.next_entry().await? {
        let Ok(mut entries) = tokio::fs::read_dir(kind.path()).await else {
            continue;
        };
        while let Some(entry) = entries.next_entry().await? {
            if removed >= 500 {
                return Ok(());
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let token = name.strip_suffix(".contenido").unwrap_or(&name);
            if token.parse::<Uuid>().is_err() || referenced.contains(token) {
                continue;
            }
            let Ok(info) = tokio::fs::symlink_metadata(entry.path()).await else {
                continue;
            };
            let Ok(modified) = info.modified() else {
                continue;
            };
            if modified >= cutoff {
                continue;
            }
            if info.is_dir() && !storage::unsafe_link(&info) {
                if let Err(error) = tokio::fs::remove_dir_all(entry.path()).await {
                    tracing::warn!(path=%entry.path().display(), %error, "temporal stage not removed");
                    continue;
                }
            } else if let Err(error) = storage::remove(&entry.path()).await {
                tracing::warn!(path=%entry.path().display(), code=error.1, "temporal file not removed");
                continue;
            }
            removed += 1;
            tracing::info!(path=%entry.path().display(), "removed stale temporal entry");
        }
    }
    Ok(())
}
