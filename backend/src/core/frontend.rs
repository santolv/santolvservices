//! The suite's pages and the ArtCraft editor builds, served by the same router (and origin) as
//! the API. The security middleware has already validated `Host`, `Origin` and the proxy headers
//! and attached the request's [`Site`](crate::web::Site); these handlers only add sessions,
//! module access and per-page CSP.
use axum::{
    Router,
    body::Body,
    extract::{FromRequestParts, Path, Request, State},
    http::StatusCode,
    response::{IntoResponse, Redirect, Response},
    routing::get,
};
use std::sync::Arc;

#[derive(Clone)]
pub struct Frontend {
    html: Arc<str>,
    account: Arc<str>,
    modules: Vec<(crate::core::manager::Service, Arc<str>)>,
    app: crate::App,
    /// The ArtCraft editors' web builds, `apps/<app>/` beside the installed executable.
    apps: Option<std::path::PathBuf>,
}

/// Each ArtCraft editor's web build and the service that grants access to it.
const EDITORS: &[(&str, &str)] = &[
    ("wordcraft", "documents"),
    ("gridcraft", "spreadsheets"),
    ("deckcraft", "presentations"),
    ("pdfcraft", "pdf"),
];
impl Frontend {
    pub fn bundled(app: crate::App) -> Self {
        Self {
            html: Self::with_shell(include_str!("../../../frontend/home/index.html")),
            account: Self::with_shell(include_str!("../../../frontend/account/index.html")),
            modules: crate::modules::REGISTERED
                .iter()
                .map(|service| (*service, Self::with_shell(service.html)))
                .collect(),
            app,
            apps: std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(|dir| dir.join("apps"))),
        }
    }
    fn with_shell(html: &str) -> Arc<str> {
        let sidebar = include_str!("../../../frontend/shared/sidebar-button.html").trim();
        let upload = include_str!("../../../frontend/shared/upload-button.html").trim();
        html.replace(
            "<!-- SANTOLV_RECORD_STYLE -->",
            concat!(
                "<style>",
                include_str!("../../../frontend/shared/records.css"),
                "</style>"
            ),
        )
        .replace(
            "<!-- SANTOLV_RECORD_SCRIPT -->",
            concat!(
                "<script>",
                include_str!("../../../frontend/shared/records.js"),
                "</script>"
            ),
        )
        .replace(
            "<!-- SANTOLV_SHELL -->",
            include_str!("../../../frontend/shared/shell.html"),
        )
        .replace(
            "<!-- SANTOLV_UPLOAD_FILE -->",
            &upload
                .replace("{{action}}", "upload")
                .replace("{{label}}", "Subir archivo"),
        )
        .replace(
            "<!-- SANTOLV_UPLOAD_PHOTO -->",
            &upload
                .replace("{{action}}", "import")
                .replace("{{label}}", "Subir fotos"),
        )
        .replace(
            "<!-- SANTOLV_OFFICE_HOST -->",
            concat!(
                "<style>",
                include_str!("../../../frontend/shared/office.css"),
                "</style><script>",
                include_str!("../../../frontend/shared/office-collab.js"),
                "</script><script>",
                include_str!("../../../frontend/shared/office-share.js"),
                "</script><script>",
                include_str!("../../../frontend/shared/office-host.js"),
                "</script>"
            ),
        )
        .replace(
            "<!-- SANTOLV_SIDEBAR_HIDE -->",
            &sidebar
                .replace("{{action}}", "hide")
                .replace("{{label}}", "Ocultar barra lateral"),
        )
        .replace(
            "<!-- SANTOLV_SIDEBAR_SHOW -->",
            &sidebar
                .replace("{{action}}", "show")
                .replace("{{label}}", "Mostrar barra lateral"),
        )
        .replacen(
            "<head>",
            &format!(
                "<head><style>{}</style><script>{}</script><script>{}</script>",
                include_str!("../../../frontend/shared/shell.css"),
                include_str!("../../../frontend/shared/calendar.js"),
                include_str!("../../../frontend/shared/shell.js")
            ),
            1,
        )
        // Suite-wide design layer: loaded after every service stylesheet so the
        // shared tokens and controls stay coherent across the whole suite.
        .replacen(
            "</head>",
            concat!(
                "<style>",
                include_str!("../../../frontend/shared/suite.css"),
                "</style></head>"
            ),
            1,
        )
        .into()
    }
}
pub fn router(s: Frontend) -> Router {
    let mut router = Router::new()
        .route("/", get(index))
        .route("/index.html", get(index))
        .route("/account", get(index))
        .route("/account/", get(index))
        .route("/apps/{app}/{*path}", get(asset));
    for (service, _) in &s.modules {
        for path in [
            service.page.to_owned(),
            format!("{}/", service.page),
            format!("{}/index.html", service.page),
        ] {
            router = router.route(&path, get(index));
        }
    }
    router.with_state(s)
}

fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert("cache-control", "no-store".parse().unwrap());
    response
}

/// The origin the middleware established for this request (always present behind it).
fn site(parts: &axum::http::request::Parts) -> Option<crate::web::Site> {
    parts.extensions.get::<crate::web::Site>().cloned()
}

/// The content type of an editor build file, or `None` for a kind it never serves.
fn asset_type(name: &str) -> Option<&'static str> {
    Some(match name.rsplit_once('.')?.1 {
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "wasm" => "application/wasm",
        "json" => "application/json",
        "css" => "text/css; charset=utf-8",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        _ => return None,
    })
}

/// A file of an ArtCraft editor's web build, for a signed-in user allowed to use that editor. The
/// path is a few plain segments (no dot files, no traversal) and must be a regular file, not a link.
async fn asset(
    State(s): State<Frontend>,
    Path((app, path)): Path<(String, String)>,
    request: Request,
) -> Response {
    let (mut parts, _) = request.into_parts();
    if site(&parts).is_none() {
        return StatusCode::FORBIDDEN.into_response();
    }
    // Authenticate first: an unknown editor name must not be distinguishable from a known
    // one without a valid session.
    parts.headers.remove("authorization");
    let user = match crate::auth::User::from_request_parts(&mut parts, &s.app).await {
        Ok(user) => user,
        Err(error) => return no_store(error.into_response()),
    };
    let Some((_, service)) = EDITORS.iter().find(|(id, _)| *id == app) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Err(error) = crate::core::manager::require_access(&s.app.db, service, user.id).await {
        return no_store(error.into_response());
    }
    let segments: Vec<&str> = path.split('/').collect();
    let plain = |segment: &&str| {
        (1..=128).contains(&segment.len())
            && !segment.starts_with('.')
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    let (Some(root), Some(kind)) = (&s.apps, segments.last().and_then(|name| asset_type(name)))
    else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if segments.len() > 4 || !segments.iter().all(plain) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let file = segments
        .iter()
        .fold(root.join(&app), |dir, segment| dir.join(segment));
    match tokio::fs::symlink_metadata(&file).await {
        Ok(meta) if meta.is_file() => {}
        _ => return StatusCode::NOT_FOUND.into_response(),
    }
    let Ok(handle) = tokio::fs::File::open(&file).await else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut response = Response::new(Body::from_stream(tokio_util::io::ReaderStream::new(handle)));
    for (key, value) in [
        ("content-type", kind),
        ("cache-control", "private, no-cache"),
        ("x-content-type-options", "nosniff"),
        ("cross-origin-resource-policy", "same-origin"),
        ("referrer-policy", "no-referrer"),
    ] {
        response
            .headers_mut()
            .insert(key, value.parse().expect("static header"));
    }
    response
}

async fn index(State(s): State<Frontend>, request: Request) -> Response {
    let (mut parts, _) = request.into_parts();
    let Some(site) = site(&parts) else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let module = s.modules.iter().find(|(service, _)| {
        parts.uri.path() == service.page
            || parts
                .uri
                .path()
                .strip_prefix(service.page)
                .is_some_and(|suffix| matches!(suffix, "/" | "/index.html"))
    });
    // Browser documents use the cookie, never a native client's bearer token.
    parts.headers.remove("authorization");
    let user = match crate::auth::User::from_request_parts(&mut parts, &s.app).await {
        Ok(user) => user,
        Err(error) if matches!(error.0, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            return if parts.uri.path() != "/" {
                no_store(Redirect::to("/").into_response())
            } else {
                render(
                    &site,
                    include_str!("../../../frontend/home/login.html"),
                    true,
                    false,
                )
            };
        }
        Err(error) => return no_store(error.into_response()),
    };
    if let Some((service, _)) = module
        && let Err(error) =
            crate::core::manager::require_access(&s.app.db, service.id, user.id).await
    {
        return no_store(error.into_response());
    }
    let allowed = match crate::core::manager::accessible(&s.app.db, user.id).await {
        Ok(allowed) => allowed,
        Err(error) => return no_store(error.into_response()),
    };
    let template = if matches!(parts.uri.path(), "/account" | "/account/") {
        &s.account
    } else {
        module.map_or(&s.html, |(_, html)| html)
    };
    // Each service link is on its own line in the templates.
    let html = template
        .lines()
        .filter(|line| {
            !s.modules.iter().any(|(service, _)| {
                !allowed.iter().any(|id| id == service.id)
                    && (line.contains(&format!("data-shell-service=\"{}\"", service.id))
                        || line.contains(&format!("class=\"service\" href=\"{}/\"", service.page)))
            })
        })
        .collect::<Vec<_>>()
        .join("\n");
    let editor = module.is_some_and(|(service, _)| EDITORS.iter().any(|(_, id)| *id == service.id));
    render(&site, &html, false, editor)
}

/// `editor`: an ArtCraft editor page, whose WebAssembly build is loaded from `/apps/` on this
/// origin. Only those pages may run WebAssembly ('wasm-unsafe-eval') and same-origin scripts.
fn render(site: &crate::web::Site, html: &str, login: bool, editor: bool) -> Response {
    let nonce = crate::auth::token();
    let html = html.replace("<script>", &format!("<script nonce=\"{nonce}\">"));
    let html = html.replace("<style>", &format!("<style nonce=\"{nonce}\">"));
    let mut response = Response::new(Body::from(html));
    for (key, value) in [
        ("content-type", "text/html; charset=utf-8".to_owned()),
        ("cache-control", "no-store".into()),
        ("x-content-type-options", "nosniff".into()),
        ("referrer-policy", "no-referrer".into()),
        ("x-frame-options", "DENY".into()),
        ("cross-origin-resource-policy", "same-origin".into()),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()".into(),
        ),
        (
            "content-security-policy",
            format!(
                "default-src 'none'; script-src 'nonce-{nonce}'{}; style-src 'nonce-{nonce}'; style-src-attr {}; connect-src {}{}; img-src 'self' blob:{}; base-uri 'none'; form-action 'none'; frame-ancestors 'none'; object-src 'none'",
                if editor {
                    " 'self' 'wasm-unsafe-eval'"
                } else {
                    ""
                },
                if login { "'none'" } else { "'unsafe-inline'" },
                // Pages call the API with relative URLs on their own origin; editors also open
                // the collaboration WebSocket there (ws/wss, which some browsers do not match
                // with 'self').
                "'self'",
                if editor {
                    format!(" {}", site.websocket_origin())
                } else {
                    String::new()
                },
                if editor { " data:" } else { "" }
            ),
        ),
    ] {
        response
            .headers_mut()
            .insert(key, value.parse().expect("validated header"));
    }
    response
}
