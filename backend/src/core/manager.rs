use crate::{
    App,
    auth::User,
    error::{Error, Result},
    files, modules,
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    extract::{FromRequestParts, Query, Request, State},
    http::{Method, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub struct Service {
    pub id: &'static str,
    pub schema: &'static str,
    pub page: &'static str,
    pub html: &'static str,
    pub uses_file_store: bool,
    pub requires: Option<&'static str>,
    pub worker: fn(App, &'static str) -> futures_util::future::BoxFuture<'static, ()>,
    pub routes: fn() -> Router<App>,
}

fn dependency(id: &str) -> Option<&'static str> {
    modules::REGISTERED
        .iter()
        .find(|service| service.id == id)?
        .requires
}

impl Service {
    pub fn app(self, core: &App) -> App {
        if self.schema == "public" {
            return core.clone();
        }
        let options = (*core.db.connect_options())
            .clone()
            .options([("search_path", format!("{},public", self.schema))]);
        let mut app = core.clone();
        // Bounded connection budget, declared: the core pool allows 14 connections
        // (plus a 2-connection journal pool). Each non-public service builds two Apps
        // (routes and worker) with a pool of 10 here and a 2-connection journal pool;
        // with 7 non-public services the worst case is 14 + 2 + 7*(10+10+2+2) = 184
        // PostgreSQL connections. Public services reuse the core pools untouched.
        // (Integration fix: a pool of 3 starved the concurrent service workers —
        // each pass holds a lease connection plus its working transaction — and
        // the photo-derivatives test timed out acquiring connections.)
        app.db = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(std::time::Duration::from_secs(5))
            .after_connect(|connection, _| {
                Box::pin(async move {
                    sqlx::query("SET statement_timeout='15s'")
                        .execute(&mut *connection)
                        .await?;
                    sqlx::query("SET lock_timeout='5s'")
                        .execute(connection)
                        .await?;
                    Ok(())
                })
            })
            .connect_lazy_with(options);
        app.journal = App::journal_pool(&app.db);
        app
    }
}

pub async fn enabled(db: &PgPool, id: &str) -> Result<bool> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM public.service_settings WHERE id=$1 AND enabled)
            AND ($2::text IS NULL OR EXISTS(SELECT 1 FROM public.service_settings WHERE id=$2 AND enabled))")
            .bind(id)
            .bind(dependency(id))
            .fetch_one(db)
            .await?,
    )
}

pub fn disabled() -> Error {
    Error(StatusCode::SERVICE_UNAVAILABLE, "service_disabled")
}

pub async fn require_access(db: &PgPool, id: &str, user_id: Uuid) -> Result<()> {
    let state: Option<(bool, bool)> = sqlx::query_as(
        "SELECT enabled AND ($3::text IS NULL OR EXISTS(
             SELECT 1 FROM public.service_settings WHERE id=$3 AND enabled
         )), EXISTS(SELECT 1 FROM public.service_user_denials
         WHERE user_id=$2 AND service_id IN ($1,$3)) FROM public.service_settings WHERE id=$1",
    )
    .bind(id)
    .bind(user_id)
    .bind(dependency(id))
    .fetch_optional(db)
    .await?;
    match state {
        Some((_, true)) => Err(Error(StatusCode::FORBIDDEN, "service_forbidden")),
        Some((false, false)) => Err(disabled()),
        Some((true, false)) => Ok(()),
        None => Err(Error(StatusCode::NOT_FOUND, "service_not_installed")),
    }
}

pub async fn accessible(db: &PgPool, user_id: Uuid) -> Result<Vec<String>> {
    let available: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM public.service_settings s WHERE enabled
         AND NOT EXISTS (SELECT 1 FROM public.service_user_denials d
                         WHERE d.user_id=$1 AND d.service_id=s.id)",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(modules::REGISTERED
        .iter()
        .filter(|service| {
            available.iter().any(|id| id == service.id)
                && service
                    .requires
                    .is_none_or(|required| available.iter().any(|id| id == required))
        })
        .map(|service| service.id.to_owned())
        .collect())
}

pub async fn lease(db: &PgPool, id: &str) -> Result<Option<Transaction<'static, Postgres>>> {
    let mut tx = db.begin().await?;
    for service in dependency(id).into_iter().chain([id]) {
        let granted: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1,0))")
                .bind(format!("service:{service}"))
                .fetch_one(&mut *tx)
                .await?;
        if !granted {
            return Ok(None);
        }
    }
    let on: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM public.service_settings WHERE id=$1 AND enabled)
            AND ($2::text IS NULL OR EXISTS(SELECT 1 FROM public.service_settings WHERE id=$2 AND enabled))",
    )
    .bind(id)
    .bind(dependency(id))
    .fetch_one(&mut *tx)
    .await?;
    Ok(on.then_some(tx))
}

pub async fn set_enabled(db: &PgPool, id: &str, on: bool) -> Result<()> {
    if !modules::REGISTERED.iter().any(|service| service.id == id) {
        return Err(Error::denied());
    }
    // Serialize with workers so a completed disable cannot leave a batch running.
    let mut tx = db.begin().await?;
    if let Some(required) = dependency(id) {
        sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))")
            .bind(format!("service:{required}"))
            .execute(&mut *tx)
            .await?;
        let ready: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM public.service_settings WHERE id=$1 AND enabled)",
        )
        .bind(required)
        .fetch_one(&mut *tx)
        .await?;
        if on && !ready {
            return Err(Error::conflict("required_service_disabled"));
        }
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("service:{id}"))
        .execute(&mut *tx)
        .await?;
    let updated = sqlx::query("UPDATE public.service_settings SET enabled=$2 WHERE id=$1")
        .bind(id)
        .bind(on)
        .execute(&mut *tx)
        .await?;
    if updated.rows_affected() == 0 {
        return Err(Error(StatusCode::NOT_FOUND, "service_not_installed"));
    }
    tx.commit().await?;
    Ok(())
}

pub async fn catalog(db: &PgPool) -> Result<Value> {
    let settings: Vec<(String, bool)> =
        sqlx::query_as("SELECT id,enabled FROM public.service_settings")
            .fetch_all(db)
            .await?;
    let items: Vec<_> = modules::REGISTERED
        .iter()
        .map(|module| {
            let setting = settings.iter().find(|(id, _)| id == module.id);
            let configured = setting.is_some_and(|(_, on)| *on);
            let ready = module
                .requires
                .is_none_or(|required| settings.iter().any(|(id, on)| id == required && *on));
            json!({"id":module.id,"installed":setting.is_some(),
                "enabled":configured && ready,"path":module.page})
        })
        .collect();
    Ok(json!({"items":items}))
}

#[derive(Clone)]
struct Registered {
    service: Service,
    app: App,
    file_routes: Router,
}

pub fn routes(core: &App) -> Router {
    let mut router = Router::new();
    let mut services = Vec::new();
    for service in modules::REGISTERED {
        let service = *service;
        let app = service.app(core);
        let auth = core.clone();
        let own_routes = (service.routes)();
        // A module whose pages use other services' APIs (the office editors) has no routes of
        // its own; axum refuses a route layer on an empty router.
        if own_routes.has_routes() {
            router = router.merge(own_routes.with_state(app.clone()).route_layer(
                middleware::from_fn(move |request: Request, next: Next| {
                    let auth = auth.clone();
                    async move {
                        let (mut parts, body) = request.into_parts();
                        let user = User::from_request_parts(&mut parts, &auth).await?;
                        require_access(&auth.db, service.id, user.id).await?;
                        Ok::<_, Error>(next.run(Request::from_parts(parts, body)).await)
                    }
                }),
            ));
        }
        if service.uses_file_store {
            services.push(Registered {
                service,
                file_routes: crate::file_store::routes().with_state(app.clone()),
                app,
            });
        }
    }
    let state = (core.clone(), services);
    router
        .route(
            "/api/v1/services",
            axum::routing::get(
                |State((core, _)): State<Dispatch>, request: Request| async move {
                    let (mut parts, _) = request.into_parts();
                    let user = User::from_request_parts(&mut parts, &core).await?;
                    let allowed = accessible(&core.db, user.id).await?;
                    let items: Vec<_> = modules::REGISTERED
                        .iter()
                        .filter(|module| allowed.iter().any(|id| id == module.id))
                        .map(|module| json!({"id":module.id,"enabled":true,"path":module.page}))
                        .collect();
                    Ok::<_, Error>(Json(json!({"items":items})))
                },
            ),
        )
        .route("/api/v1/activity/recent", axum::routing::get(activity))
        .fallback(dispatch)
        .with_state(state)
}

type Dispatch = (App, Vec<Registered>);

async fn dispatch(State((core, services)): State<Dispatch>, request: Request) -> Result<Response> {
    let (mut parts, body) = request.into_parts();
    // Authenticate before routing: unknown paths get the same uniform 401 as known ones,
    // so the dispatcher never leaks which file-store patterns exist.
    let user = User::from_request_parts(&mut parts, &core).await?;
    let mut path = parts.uri.path().split('/').skip(1);
    if path.next() != Some("api") || path.next() != Some("v1") {
        return Err(Error::denied());
    }
    let collection = path.next();
    let id = path.next().map(str::to_owned);
    let kind = match (collection, id.as_deref(), path.next(), path.next()) {
        (
            Some("nodes"),
            Some(_),
            None | Some("touch" | "trash" | "restore" | "purge" | "content"),
            None,
        ) => "nodes",
        (Some("spaces"), Some(_), Some("nodes"), None) => "spaces",
        (Some("uploads"), Some(_), None | Some("content" | "complete"), None) => "uploads",
        (Some("uploads"), None, None, None) if parts.method == Method::POST => "spaces",
        _ => return Err(Error::denied()),
    };
    let (id, body) = if let Some(id) = id {
        (
            id.parse::<Uuid>().map_err(|_| Error::bad("invalid_id"))?,
            body,
        )
    } else {
        let bytes = to_bytes(body, 128 * 1024)
            .await
            .map_err(|_| Error(StatusCode::PAYLOAD_TOO_LARGE, "invalid_upload_request"))?;
        let create: crate::uploads::Create =
            serde_json::from_slice(&bytes).map_err(|_| Error::bad("invalid_upload_request"))?;
        (create.space_id, Body::from(bytes))
    };
    let table = match kind {
        "nodes" => "nodes",
        "uploads" => "uploads",
        _ => "spaces",
    };
    let installed: Vec<String> = sqlx::query_scalar("SELECT id FROM public.service_settings")
        .fetch_all(&core.db)
        .await?;
    for module in services {
        if !installed.iter().any(|id| id == module.service.id) {
            continue;
        }
        // Explicit per-service schema (never the connection search_path fallback): only a
        // literal allowlisted schema may qualify the table name.
        let lookup: &'static str = match (module.service.schema, table) {
            ("public", "nodes") => "SELECT EXISTS(SELECT 1 FROM public.nodes WHERE id=$1)",
            ("public", "uploads") => "SELECT EXISTS(SELECT 1 FROM public.uploads WHERE id=$1)",
            ("public", "spaces") => "SELECT EXISTS(SELECT 1 FROM public.spaces WHERE id=$1)",
            ("photos", "nodes") => "SELECT EXISTS(SELECT 1 FROM photos.nodes WHERE id=$1)",
            ("photos", "uploads") => "SELECT EXISTS(SELECT 1 FROM photos.uploads WHERE id=$1)",
            ("photos", "spaces") => "SELECT EXISTS(SELECT 1 FROM photos.spaces WHERE id=$1)",
            ("calendar", "nodes") => "SELECT EXISTS(SELECT 1 FROM calendar.nodes WHERE id=$1)",
            ("calendar", "uploads") => "SELECT EXISTS(SELECT 1 FROM calendar.uploads WHERE id=$1)",
            ("calendar", "spaces") => "SELECT EXISTS(SELECT 1 FROM calendar.spaces WHERE id=$1)",
            ("notes", "nodes") => "SELECT EXISTS(SELECT 1 FROM notes.nodes WHERE id=$1)",
            ("notes", "uploads") => "SELECT EXISTS(SELECT 1 FROM notes.uploads WHERE id=$1)",
            ("notes", "spaces") => "SELECT EXISTS(SELECT 1 FROM notes.spaces WHERE id=$1)",
            ("notion", "nodes") => "SELECT EXISTS(SELECT 1 FROM notion.nodes WHERE id=$1)",
            ("notion", "uploads") => "SELECT EXISTS(SELECT 1 FROM notion.uploads WHERE id=$1)",
            ("notion", "spaces") => "SELECT EXISTS(SELECT 1 FROM notion.spaces WHERE id=$1)",
            ("tasks", "nodes") => "SELECT EXISTS(SELECT 1 FROM tasks.nodes WHERE id=$1)",
            ("tasks", "uploads") => "SELECT EXISTS(SELECT 1 FROM tasks.uploads WHERE id=$1)",
            ("tasks", "spaces") => "SELECT EXISTS(SELECT 1 FROM tasks.spaces WHERE id=$1)",
            ("contacts", "nodes") => "SELECT EXISTS(SELECT 1 FROM contacts.nodes WHERE id=$1)",
            ("contacts", "uploads") => "SELECT EXISTS(SELECT 1 FROM contacts.uploads WHERE id=$1)",
            ("contacts", "spaces") => "SELECT EXISTS(SELECT 1 FROM contacts.spaces WHERE id=$1)",
            ("mail", "nodes") => "SELECT EXISTS(SELECT 1 FROM mail.nodes WHERE id=$1)",
            ("mail", "uploads") => "SELECT EXISTS(SELECT 1 FROM mail.uploads WHERE id=$1)",
            ("mail", "spaces") => "SELECT EXISTS(SELECT 1 FROM mail.spaces WHERE id=$1)",
            _ => continue,
        };
        if sqlx::query_scalar::<_, bool>(lookup)
            .bind(id)
            .fetch_one(&core.db)
            .await?
        {
            // A forbidden service is indistinguishable from a missing object (404);
            // 503 survives only when the user may use the service but it is disabled.
            match require_access(&core.db, module.service.id, user.id).await {
                Ok(()) => {}
                Err(error) if error.1 == "service_forbidden" => {
                    return Err(Error::denied());
                }
                Err(error) => return Err(error),
            }
            return Ok(module
                .file_routes
                .oneshot(Request::from_parts(parts, body))
                .await
                .unwrap());
        }
    }
    Ok(Error::denied().into_response())
}

async fn activity(
    State((core, services)): State<Dispatch>,
    Query(query): Query<files::RecentQuery>,
    request: Request,
) -> Result<Json<Value>> {
    let (mut parts, _) = request.into_parts();
    let user = User::from_request_parts(&mut parts, &core).await?;
    let mut items = Vec::new();
    let mut boundary = None;
    let allowed = accessible(&core.db, user.id).await?;
    for module in services {
        if !allowed.iter().any(|id| id == module.service.id) {
            continue;
        }
        let mut page = files::recent_items(&module.app, user.id, query.clone()).await?;
        items.append(&mut page.items);
        boundary = boundary.max(page.boundary);
    }
    items.sort_unstable_by_key(|item| std::cmp::Reverse(files::recent_key(item)));
    if let Some(key) = boundary {
        items.retain(|item| files::recent_key(item) >= key);
    }
    if items.len() > 100 {
        boundary = Some(files::recent_key(&items[99]));
        items.truncate(100);
    }
    Ok(Json(
        json!({"items":items,"next_cursor":boundary.map(|(stamp,id)|format!("{stamp}:{id}"))}),
    ))
}

pub async fn console(app: &App, args: &[String]) -> Result<Value> {
    match args {
        [action] if action == "list" => catalog(&app.db).await,
        [action, id] if action == "enable" || action == "disable" => {
            let on = action == "enable";
            set_enabled(&app.db, id, on).await?;
            Ok(json!({"id":id,"enabled":on}))
        }
        _ => Err(Error::bad(
            "usage: services list | services enable ID | services disable ID",
        )),
    }
}

async fn maintenance(s: &App) -> Result<()> {
    sqlx::query("DELETE FROM sessions WHERE expires_at<now()")
        .execute(&s.db)
        .await?;
    sqlx::query("DELETE FROM rate_limits WHERE window_start<now()-interval '15 minutes'")
        .execute(&s.db)
        .await?;
    sqlx::query("DELETE FROM login_failures WHERE updated_at<now()-interval '1 hour'")
        .execute(&s.db)
        .await?;
    sqlx::query("DELETE FROM idempotency WHERE created_at<now()-interval '7 days'")
        .execute(&s.db)
        .await?;
    crate::storage::cleanup_legacy_roots(&s.root).await?;
    Ok(())
}
pub async fn run(core: App) {
    use std::{collections::HashMap, time::Duration};
    // Supervised workers: a panicked service task is logged and restarted with capped
    // exponential backoff (5s -> 60s); a worker that ran at least a minute restarts at
    // the initial backoff. A worker that completes normally (e.g. the noop workers of
    // services without a real background task) is logged once and not relaunched.
    struct Supervised {
        service: Service,
        app: App,
        backoff: Duration,
        started: std::time::Instant,
    }
    let mut workers: tokio::task::JoinSet<(&'static str, bool)> = tokio::task::JoinSet::new();
    let mut running: HashMap<&'static str, Supervised> = HashMap::new();
    let mut pending: Vec<(std::time::Instant, &'static str)> = Vec::new();
    let spawn_worker = |workers: &mut tokio::task::JoinSet<(&'static str, bool)>,
                        running: &mut HashMap<&'static str, Supervised>,
                        id: &'static str| {
        let entry = running.get_mut(id).expect("supervised service present");
        entry.started = std::time::Instant::now();
        let app = entry.app.clone();
        let worker = entry.service.worker;
        // catch_unwind keeps the service id available even when the worker panics.
        workers.spawn(async move {
            use futures_util::FutureExt;
            let result = std::panic::AssertUnwindSafe((worker)(app, id))
                .catch_unwind()
                .await;
            (id, result.is_err())
        });
    };
    for service in modules::REGISTERED {
        running.insert(
            service.id,
            Supervised {
                service: *service,
                app: service.app(&core),
                backoff: Duration::from_secs(5),
                started: std::time::Instant::now(),
            },
        );
        spawn_worker(&mut workers, &mut running, service.id);
    }
    let mut last_maintenance = std::time::Instant::now() - Duration::from_secs(10);
    loop {
        if last_maintenance.elapsed() >= Duration::from_secs(10) {
            last_maintenance = std::time::Instant::now();
            if let Err(error) = maintenance(&core).await {
                tracing::error!(%error,"core maintenance failed");
            }
        }
        let now = std::time::Instant::now();
        let due: Vec<&'static str> = pending
            .iter()
            .filter(|(at, _)| *at <= now)
            .map(|(_, id)| *id)
            .collect();
        pending.retain(|(at, _)| *at > now);
        for id in due {
            spawn_worker(&mut workers, &mut running, id);
        }
        let until_restart = pending
            .iter()
            .map(|(at, _)| at.saturating_duration_since(std::time::Instant::now()))
            .min()
            .unwrap_or(Duration::from_secs(10))
            .min(Duration::from_secs(10));
        tokio::select! {
            joined = workers.join_next(), if !workers.is_empty() => {
                match joined {
                    Some(Ok((id, panicked))) => {
                        if panicked {
                            tracing::error!(service=%id, "service worker panicked; scheduling restart");
                            if let Some(entry) = running.get_mut(id) {
                                if entry.started.elapsed() >= Duration::from_secs(60) {
                                    entry.backoff = Duration::from_secs(5);
                                }
                                let restart_at = std::time::Instant::now() + entry.backoff;
                                entry.backoff = (entry.backoff * 2).min(Duration::from_secs(60));
                                pending.push((restart_at, id));
                            }
                        } else {
                            tracing::info!(service=%id, "service worker completed");
                            running.remove(id);
                        }
                    }
                    Some(Err(error)) => {
                        tracing::error!(%error, "service worker task failed unexpectedly");
                    }
                    None => {}
                }
            }
            _ = tokio::time::sleep(until_restart) => {}
        }
    }
}
