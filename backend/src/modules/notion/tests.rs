use std::{borrow::Cow, sync::Arc};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::{PgPool, migrate::Migrator};
use tokio::sync::Semaphore;
use tower::ServiceExt;
use uuid::Uuid;

use crate::{App, auth, core::manager, router};

const NOTION: &str = "/api/v1/notion";
const NOTES: &str = "/api/v1/notes";

async fn user(db: &PgPool, name: &str) -> (Uuid, String) {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO public.users (id, username, password_hash) VALUES ($1, $2, 'test')")
        .bind(id)
        .bind(name)
        .execute(db)
        .await
        .unwrap();
    let token = auth::token();
    sqlx::query(
        "INSERT INTO public.sessions (token_hash, user_id, csrf_hash, expires_at)
         VALUES ($1, $2, 'test', now() + interval '1 minute')",
    )
    .bind(auth::hash(&token))
    .bind(id)
    .execute(db)
    .await
    .unwrap();
    (id, token)
}

async fn call(
    api: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
    expected: StatusCode,
) -> Value {
    let generated = format!("auto-{}", Uuid::new_v4());
    call_idem(api, method, path, token, body, Some(&generated), expected).await
}

async fn call_idem(
    api: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Value,
    key: Option<&str>,
    expected: StatusCode,
) -> Value {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost:8443");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    if method == "POST"
        && let Some(key) = key
    {
        request = request.header("idempotency-key", key);
    }
    let body = if body.is_null() {
        Body::empty()
    } else {
        request = request.header("content-type", "application/json");
        Body::from(body.to_string())
    };
    let response = api
        .clone()
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        expected,
        "{method} {path}: {}",
        String::from_utf8_lossy(&bytes)
    );
    if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    }
}

fn app_state(db: PgPool, root: &tempfile::TempDir) -> App {
    App {
        journal: App::journal_pool(&db),
        db,
        root: root.path().into(),
        origin: "http://localhost:8443".into(),
        public: Default::default(),
        secure: false,
        hashes: Arc::new(Semaphore::new(2)),
        transfers: Arc::new(Semaphore::new(8)),
        user_transfers: Default::default(),
        quota: 10 * 1024 * 1024,
        requests: Arc::new(Semaphore::new(128)),
        retention_days: 30,
    }
}

#[sqlx::test]
async fn markdown_hierarchy_revisions_and_images_are_private(db: PgPool) {
    use image::ImageEncoder;

    let root = tempfile::tempdir().unwrap();
    let api = router(app_state(db.clone(), &root));
    let (_, owner) = user(&db, "markdown-owner").await;
    let (_, visitor) = user(&db, "markdown-visitor").await;
    let owner_auth = Some(owner.as_str());
    let visitor_auth = Some(visitor.as_str());
    manager::set_enabled(&db, "notion", true).await.unwrap();

    let parent = call(
        &api,
        "POST",
        NOTION,
        owner_auth,
        json!({"title":"Padre","content":"## Título\n\n- [x] Lista"}),
        StatusCode::CREATED,
    )
    .await;
    let id = parent["id"].as_str().unwrap();
    let path = format!("{NOTION}/{id}");
    let child_body = json!({"title":"Hija","content":"**Texto**","parent_id":id});
    call(
        &api,
        "POST",
        NOTION,
        visitor_auth,
        child_body.clone(),
        StatusCode::NOT_FOUND,
    )
    .await;
    let child = call(
        &api,
        "POST",
        NOTION,
        owner_auth,
        child_body,
        StatusCode::CREATED,
    )
    .await;
    let child_path = format!("{NOTION}/{}", child["id"].as_str().unwrap());
    assert_eq!(child["parent_id"], id);
    let cycle = call(
        &api,
        "PUT",
        &format!("{path}/parent"),
        owner_auth,
        json!({"parent_id":child["id"],"revision":parent["updated_at"]}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(cycle["error"]["code"], "note_cycle");
    call(
        &api,
        "PUT",
        &format!("{child_path}/parent"),
        visitor_auth,
        json!({"parent_id":null,"revision":parent["updated_at"]}),
        StatusCode::NOT_FOUND,
    )
    .await;

    let edit = json!({"title":"Padre","content":"**Cambio**","archived":false,"revision":parent["updated_at"]});
    let edited = call(&api, "PUT", &path, owner_auth, edit.clone(), StatusCode::OK).await;
    let conflict = call(&api, "PUT", &path, owner_auth, edit, StatusCode::CONFLICT).await;
    assert_eq!(conflict["error"]["code"], "note_conflict");
    let summary = call(
        &api,
        "GET",
        &format!("{NOTION}?summary=true&q=Cambio"),
        owner_auth,
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(summary["items"][0]["id"], id);
    assert_eq!(summary["items"][0]["content"], "");

    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(&[20, 80, 120, 255], 1, 1, image::ExtendedColorType::Rgba8)
        .unwrap();
    let upload_path = format!("{path}/images");
    let attach = |token: &str, data: Vec<u8>| {
        Request::builder()
            .method("POST")
            .uri(&upload_path)
            .header("host", "localhost:8443")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::from(data))
            .unwrap()
    };
    assert_eq!(
        api.clone()
            .oneshot(attach(&visitor, png.clone()))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        api.clone()
            .oneshot(attach(&owner, b"<svg/>".to_vec()))
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let uploaded = api
        .clone()
        .oneshot(attach(&owner, png.clone()))
        .await
        .unwrap();
    assert_eq!(uploaded.status(), StatusCode::CREATED);
    let attachment: Value =
        serde_json::from_slice(&to_bytes(uploaded.into_body(), 4096).await.unwrap()).unwrap();
    let image_path = attachment["url"].as_str().unwrap();
    let image = |token: &str| {
        Request::builder()
            .uri(image_path)
            .header("host", "localhost:8443")
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        api.clone().oneshot(image(&visitor)).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let downloaded = api.clone().oneshot(image(&owner)).await.unwrap();
    assert_eq!(downloaded.headers()["content-type"], "image/png");
    assert_eq!(to_bytes(downloaded.into_body(), 4096).await.unwrap(), png);

    call(
        &api,
        "DELETE",
        &format!("{path}?revision={}", edited["updated_at"].as_str().unwrap()),
        owner_auth,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    assert_eq!(
        api.clone().oneshot(image(&owner)).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let orphan = call(
        &api,
        "GET",
        &child_path,
        owner_auth,
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert!(orphan["parent_id"].is_null());
    assert_eq!(orphan["content"], "**Texto**");
}

#[sqlx::test(migrations = false)]
async fn split_copies_the_block_library_without_changing_original_notes(db: PgPool) {
    let full = sqlx::migrate!("./migrations");
    let previous = Migrator {
        migrations: Cow::Owned(full.iter().filter(|m| m.version < 30).cloned().collect()),
        ..Migrator::DEFAULT
    };
    previous.run(&db).await.unwrap();
    let (owner, token) = user(&db, "notion-migration-owner").await;
    let (denied, denied_token) = user(&db, "notion-migration-denied").await;
    manager::set_enabled(&db, "notes", true).await.unwrap();
    sqlx::query("INSERT INTO public.service_user_denials VALUES ($1,'notes')")
        .bind(denied)
        .execute(&db)
        .await
        .unwrap();

    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    let attachment = Uuid::new_v4();
    let task = Uuid::new_v4();
    let markdown = format!(
        "## Página raíz\n\n[Hija](/notes/?id={child})\n\n![Imagen](/api/v1/notes/images/{attachment})"
    );
    sqlx::query(
        "INSERT INTO notes.notes (id,owner_id,title,content,parent_id,archived_at)
        VALUES ($1,$2,'Raíz',$3,NULL,NULL), ($4,$2,'Hija','**Contenido hijo**',$1,now())",
    )
    .bind(parent)
    .bind(owner)
    .bind(&markdown)
    .bind(child)
    .execute(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO notes.images VALUES ($1,$2,$3,'image/png',$4)")
        .bind(attachment)
        .bind(owner)
        .bind(parent)
        .bind(b"private original".as_slice())
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO tasks.tasks (id,owner_id,title,status,priority,note_id)
        VALUES ($1,$2,'Original','pending','normal',$3)",
    )
    .bind(task)
    .bind(owner)
    .bind(parent)
    .execute(&db)
    .await
    .unwrap();

    let before: Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(n) ORDER BY id) FROM notes.notes n")
            .fetch_one(&db)
            .await
            .unwrap();
    full.run(&db).await.unwrap();
    let after: Value =
        sqlx::query_scalar("SELECT jsonb_agg(to_jsonb(n) ORDER BY id) FROM notes.notes n")
            .fetch_one(&db)
            .await
            .unwrap();
    let copied: Value = sqlx::query_scalar(
        "SELECT jsonb_agg(to_jsonb(n) - 'source_note_id' ORDER BY id) FROM notion.pages n",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(before, after);
    assert_eq!(before, copied);
    let bytes_equal: bool = sqlx::query_scalar(
        "SELECT a.content=b.content AND a.note_id=b.page_id
        FROM notes.images a JOIN notion.images b USING(id) WHERE a.id=$1",
    )
    .bind(attachment)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(bytes_equal);

    let root = tempfile::tempdir().unwrap();
    let api = router(app_state(db.clone(), &root));
    let notion_page = format!("{NOTION}/{parent}");
    let notes_page = format!("{NOTES}/{parent}");
    call(
        &api,
        "GET",
        &notion_page,
        None,
        Value::Null,
        StatusCode::UNAUTHORIZED,
    )
    .await;
    call(
        &api,
        "GET",
        &notion_page,
        Some(&denied_token),
        Value::Null,
        StatusCode::FORBIDDEN,
    )
    .await;
    let page = call(
        &api,
        "GET",
        &notion_page,
        Some(&token),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(page["source_note_id"], parent.to_string());
    assert_eq!(page["content"], markdown);

    manager::set_enabled(&db, "notes", false).await.unwrap();
    call(
        &api,
        "GET",
        &notes_page,
        Some(&token),
        Value::Null,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    call(
        &api,
        "GET",
        &notion_page,
        Some(&token),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    manager::set_enabled(&db, "notes", true).await.unwrap();
    manager::set_enabled(&db, "notion", false).await.unwrap();
    call(
        &api,
        "GET",
        &notion_page,
        Some(&token),
        Value::Null,
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    call(
        &api,
        "GET",
        &notes_page,
        Some(&token),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    manager::set_enabled(&db, "notion", true).await.unwrap();
    let edited_page = call(&api,"PUT",&notion_page,Some(&token),
        json!({"title":"Solo Notion","content":"Copia editada","archived":false,"revision":page["updated_at"]}),
        StatusCode::OK).await;
    let original = call(
        &api,
        "GET",
        &notes_page,
        Some(&token),
        Value::Null,
        StatusCode::OK,
    )
    .await;
    assert_eq!(original["title"], "Raíz");
    assert_eq!(original["content"], markdown);
    call(
        &api,
        "DELETE",
        &format!(
            "{notion_page}?revision={}",
            edited_page["updated_at"].as_str().unwrap()
        ),
        Some(&token),
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
    let link: Uuid = sqlx::query_scalar("SELECT note_id FROM tasks.tasks WHERE id=$1")
        .bind(task)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(link, parent);
    let remains: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM notes.images WHERE id=$1)
        AND NOT EXISTS(SELECT 1 FROM notion.images WHERE id=$1)",
    )
    .bind(attachment)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(remains);
    let child_still_attached: Option<Uuid> =
        sqlx::query_scalar("SELECT parent_id FROM notes.notes WHERE id=$1")
            .bind(child)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(child_still_attached, Some(parent));
}

#[sqlx::test]
async fn revisions_and_idempotency_keys_are_enforced(db: PgPool) {
    let root = tempfile::tempdir().unwrap();
    let api = router(app_state(db.clone(), &root));
    let (_, owner) = user(&db, "rev-owner").await;
    let owner = Some(owner.as_str());
    manager::set_enabled(&db, "notion", true).await.unwrap();

    let missing = call_idem(
        &api,
        "POST",
        NOTION,
        owner,
        json!({"title":"Sin clave","content":""}),
        None,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(missing["error"]["code"], "idempotency_key_required");

    let payload = json!({"title":"Página","content":"Texto","parent_id":null});
    let first = call_idem(
        &api,
        "POST",
        NOTION,
        owner,
        payload.clone(),
        Some("page-key-1"),
        StatusCode::CREATED,
    )
    .await;
    let replay = call_idem(
        &api,
        "POST",
        NOTION,
        owner,
        payload,
        Some("page-key-1"),
        StatusCode::CREATED,
    )
    .await;
    assert_eq!(replay["id"], first["id"]);
    let reused = call_idem(
        &api,
        "POST",
        NOTION,
        owner,
        json!({"title":"Otra","content":"Texto","parent_id":null}),
        Some("page-key-1"),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(reused["error"]["code"], "idempotency_key_reused");

    let path = format!("{NOTION}/{}", first["id"].as_str().unwrap());
    let no_revision = call(
        &api,
        "PUT",
        &path,
        owner,
        json!({"title":"X","content":"","archived":false}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(no_revision["error"]["code"], "missing_revision");
    let edited = call(
        &api,
        "PUT",
        &path,
        owner,
        json!({"title":"X","content":"Nuevo","archived":false,"revision":first["updated_at"]}),
        StatusCode::OK,
    )
    .await;
    let stale = call(
        &api,
        "PUT",
        &path,
        owner,
        json!({"title":"Y","content":"","archived":false,"revision":first["updated_at"]}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(stale["error"]["code"], "note_conflict");

    let parent_path = format!("{path}/parent");
    let move_no_revision = call(
        &api,
        "PUT",
        &parent_path,
        owner,
        json!({"parent_id":null}),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(move_no_revision["error"]["code"], "missing_revision");
    let move_stale = call(
        &api,
        "PUT",
        &parent_path,
        owner,
        json!({"parent_id":null,"revision":first["updated_at"]}),
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(move_stale["error"]["code"], "note_conflict");
    call(
        &api,
        "PUT",
        &parent_path,
        owner,
        json!({"parent_id":null,"revision":edited["updated_at"]}),
        StatusCode::NO_CONTENT,
    )
    .await;
    let moved = call(&api, "GET", &path, owner, Value::Null, StatusCode::OK).await;
    assert_ne!(moved["updated_at"], edited["updated_at"]);

    let delete_no_revision = call(
        &api,
        "DELETE",
        &path,
        owner,
        Value::Null,
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(delete_no_revision["error"]["code"], "missing_revision");
    let delete_stale = call(
        &api,
        "DELETE",
        &format!("{path}?revision={}", edited["updated_at"].as_str().unwrap()),
        owner,
        Value::Null,
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(delete_stale["error"]["code"], "note_conflict");
    call(
        &api,
        "DELETE",
        &format!("{path}?revision={}", moved["updated_at"].as_str().unwrap()),
        owner,
        Value::Null,
        StatusCode::NO_CONTENT,
    )
    .await;
}
