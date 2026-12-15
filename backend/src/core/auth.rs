use crate::{
    App,
    error::{Error, Result},
};
use argon2::{
    Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version,
    password_hash::{SaltString, rand_core::OsRng},
};
use axum::{
    Json,
    extract::{ConnectInfo, FromRequestParts, State},
    http::{HeaderMap, StatusCode, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

pub const SESSION_SECONDS: i64 = 2 * 60 * 60;
fn cookie_session(headers: &HeaderMap) -> Result<Option<&str>> {
    // Duplicate credentials are accepted only when every `drive_session` value is identical;
    // conflicting duplicates are an ambiguous credential and are refused.
    let mut values = headers
        .get_all("cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().strip_prefix("drive_session="));
    let first = values.next();
    if values.any(|value| value != first.unwrap_or_default()) {
        return Err(Error::auth());
    }
    Ok(first)
}
/// Constant-time comparison of two hex strings (decoded first), without extra dependencies.
fn ct_eq_hex(a: &str, b: &str) -> bool {
    let (Ok(a), Ok(b)) = (hex::decode(a), hex::decode(b)) else {
        return false;
    };
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as u32;
    }
    diff == 0
}
/// The real TCP peer of a tunneled request, kept beside the `Cf-Connecting-Ip` address the
/// security middleware installs as `ConnectInfo` for public requests (for login logging).
#[derive(Clone, Copy, Debug)]
pub struct RealPeer(pub std::net::IpAddr);
fn csrf_for(raw: &str) -> String {
    hash(&format!("SantolvDrive CSRF v1:{raw}"))
}

pub fn hash(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}
pub fn token() -> String {
    let mut b = [0; 32];
    rand::thread_rng().fill_bytes(&mut b);
    hex::encode(b)
}
pub fn username(value: &str) -> Result<String> {
    let v = value.trim().to_ascii_lowercase();
    if !(3..=64).contains(&v.len())
        || !crate::storage::portable_username(&v)
        || !v
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Error::bad(
            "username_3_to_64_ascii_letters_digits_dot_dash_underscore",
        ));
    }
    Ok(v)
}
pub fn validate_password(p: &str) -> Result<()> {
    validate_password_inner(None, p)
}
/// Password policy for a named account: at least 12 characters and 12..=1024 bytes, never
/// the username itself (case-insensitive) and never one repeated character.
pub fn validate_password_for(username: &str, p: &str) -> Result<()> {
    validate_password_inner(Some(username), p)
}
fn validate_password_inner(username: Option<&str>, p: &str) -> Result<()> {
    let bad = || Error::bad("password_length_12_to_1024_bytes");
    if p.chars().count() < 12 || !(12..=1024).contains(&p.len()) {
        return Err(bad());
    }
    if let Some(username) = username {
        let username = username.trim().to_lowercase();
        if !username.is_empty() && p.to_lowercase() == username {
            return Err(bad());
        }
    }
    let mut chars = p.chars();
    if let Some(first) = chars.next()
        && chars.all(|c| c == first)
    {
        return Err(bad());
    }
    Ok(())
}
/// The single Argon2id configuration used for every hash, verification and dummy operation.
fn argon2() -> Argon2<'static> {
    let params = Params::new(19_456, 2, 1, Some(32)).expect("fixed Argon2id parameters");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}
fn hash_password_blocking(password: &str) -> Option<String> {
    argon2()
        .hash_password(password.as_bytes(), &SaltString::generate(&mut OsRng))
        .map(|p| p.to_string())
        .ok()
}
/// Exactly one Argon2 operation per attempt: a malformed or missing stored PHC runs a dummy
/// hash (fresh `OsRng` salt) and returns false instead of short-circuiting the timing.
fn verify_or_dummy(password: &str, stored: Option<&str>) -> bool {
    match stored.and_then(|s| PasswordHash::new(s).ok()) {
        Some(h) => argon2().verify_password(password.as_bytes(), &h).is_ok(),
        None => {
            let _ = hash_password_blocking(password);
            false
        }
    }
}
/// Whether a PHC string is not Argon2id or sits below the current parameter floor
/// (`m=19456,t=2,p=1`), so a successful login should transparently rehash it.
fn phc_params_below_floor(phc: &str) -> bool {
    if !phc.starts_with("$argon2id$") {
        return true;
    }
    let Some(params) = phc.split('$').find(|s| s.starts_with("m=")) else {
        return true;
    };
    let (mut m, mut t, mut p) = (0u32, 0u32, 0u32);
    for kv in params.split(',') {
        match kv.split_once('=') {
            Some(("m", v)) => m = v.parse().unwrap_or(0),
            Some(("t", v)) => t = v.parse().unwrap_or(0),
            Some(("p", v)) => p = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    m < 19_456 || t < 2 || p < 1
}
pub async fn password_hash(s: &App, password: String) -> Result<String> {
    validate_password(&password)?;
    let permit = s
        .hashes
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error(StatusCode::TOO_MANY_REQUESTS, "password_capacity"))?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hash_password_blocking(&password).ok_or_else(Error::unavailable)
    })
    .await
    .map_err(|_| Error::unavailable())?
}
#[derive(Clone)]
pub struct Principal {
    pub id: Uuid,
    pub session: String,
    pub account_type: String,
    pub must_change_password: bool,
}
pub struct User {
    pub id: Uuid,
}
impl FromRequestParts<App> for Principal {
    type Rejection = Error;
    async fn from_request_parts(p: &mut Parts, s: &App) -> Result<Self> {
        let bearer = p
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        let cookie = cookie_session(&p.headers)?;
        if (cookie.is_some() && bearer.is_some())
            || p.headers.get_all("authorization").iter().count() > 1
        {
            return Err(Error::auth());
        }
        let raw = cookie
            .or(bearer)
            .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(Error::auth)?;
        let session = hash(raw);
        let r=sqlx::query("SELECT s.user_id,s.csrf_hash,u.account_type,u.must_change_password FROM sessions s JOIN users u ON u.id=s.user_id WHERE s.token_hash=$1 AND s.expires_at>now() AND NOT u.disabled AND u.account_type='user'").bind(&session).fetch_optional(&s.db).await?.ok_or_else(Error::auth)?;
        if cookie.is_some()
            && !matches!(
                p.method,
                axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
            )
        {
            let csrf = p
                .headers
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if csrf.len() != 64 || !ct_eq_hex(&hash(csrf), &r.get::<String, _>("csrf_hash")) {
                return Err(Error(StatusCode::FORBIDDEN, "csrf_required"));
            }
        }
        Ok(Self {
            id: r.get("user_id"),
            session,
            account_type: r.get("account_type"),
            must_change_password: r.get("must_change_password"),
        })
    }
}
impl FromRequestParts<App> for User {
    type Rejection = Error;
    async fn from_request_parts(p: &mut Parts, s: &App) -> Result<Self> {
        let i = Principal::from_request_parts(p, s).await?;
        if i.account_type != "user" {
            return Err(Error(
                StatusCode::FORBIDDEN,
                "administrator_has_no_drive_access",
            ));
        }
        if i.must_change_password {
            return Err(Error(StatusCode::FORBIDDEN, "password_change_required"));
        }
        Ok(Self { id: i.id })
    }
}
/// The origin this request was made to, or why it is refused. Local requests name this server
/// (`localhost`, `127.0.0.1` or `[::1]` on its port) and must not carry proxy headers. Requests
/// through Cloudflare Tunnel name a configured public host and must carry exactly the headers
/// `cloudflared` adds: HTTPS at the edge (`X-Forwarded-Proto`) and the visitor's address
/// (`Cf-Connecting-Ip`, used for rate limits instead of the tunnel's loopback address).
fn site(
    s: &App,
    headers: &HeaderMap,
) -> std::result::Result<(crate::web::Site, Option<std::net::IpAddr>), &'static str> {
    let mut hosts = headers.get_all("host").iter();
    let (Some(host), None) = (hosts.next(), hosts.next()) else {
        return Err("host_not_allowed");
    };
    let host = host
        .to_str()
        .map_err(|_| "host_not_allowed")?
        .to_ascii_lowercase();
    let single = |name: &str| {
        let mut values = headers.get_all(name).iter();
        match (values.next(), values.next()) {
            (Some(value), None) => value.to_str().ok(),
            _ => None,
        }
    };
    if valid_host(s, &host) {
        // The local deployment has no proxy: forwarded metadata must not change its trust boundary.
        if PROXY_HEADERS.iter().any(|h| headers.contains_key(*h)) {
            return Err("proxy_not_configured");
        }
        let scheme = if s.secure { "https" } else { "http" };
        return Ok((
            crate::web::Site {
                origin: format!("{scheme}://{host}"),
                public: false,
            },
            None,
        ));
    }
    if !s.public.allows(&host) {
        return Err("host_not_allowed");
    }
    // cloudflared never sends these; their presence means another proxy is in the path.
    if ["forwarded", "x-forwarded-host", "x-real-ip"]
        .iter()
        .any(|h| headers.contains_key(*h))
    {
        return Err("proxy_not_configured");
    }
    if single("x-forwarded-proto") != Some("https") {
        return Err("https_required");
    }
    let client = single("cf-connecting-ip")
        .and_then(|ip| ip.trim().parse::<std::net::IpAddr>().ok())
        .ok_or("proxy_not_configured")?;
    // The tunnel only ever reports a real public visitor address; anything non-global
    // (loopback, private, link-local, multicast, unspecified, reserved or documentation)
    // means the header was forged on the way in.
    if !crate::web::is_global_ip(client) {
        return Err("proxy_not_configured");
    }
    if headers.contains_key("x-forwarded-for") {
        let forwarded =
            single("x-forwarded-for").and_then(|ip| ip.trim().parse::<std::net::IpAddr>().ok());
        if forwarded != Some(client) {
            return Err("proxy_not_configured");
        }
    }
    Ok((
        crate::web::Site {
            origin: format!("https://{host}"),
            public: true,
        },
        Some(client),
    ))
}

const PROXY_HEADERS: [&str; 7] = [
    "forwarded",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-proto",
    "x-real-ip",
    "cf-connecting-ip",
    "cf-visitor",
];

/// Security headers applied to every response, including the middleware's early refusals.
fn apply_security_headers(mut response: Response, secure: bool, public: bool) -> Response {
    for (k, v) in [
        ("x-content-type-options", "nosniff"),
        ("referrer-policy", "no-referrer"),
    ] {
        response.headers_mut().insert(k, v.parse().unwrap());
    }
    response
        .headers_mut()
        .entry("cache-control")
        .or_insert("no-store".parse().unwrap());
    response
        .headers_mut()
        .entry("content-security-policy")
        .or_insert(
            "default-src 'none'; frame-ancestors 'none'"
                .parse()
                .unwrap(),
        );
    if secure || public {
        response.headers_mut().insert(
            "strict-transport-security",
            "max-age=31536000".parse().unwrap(),
        );
    }
    response
}

pub async fn security(
    State(s): State<App>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let _permit = match s.requests.clone().try_acquire_owned() {
        Ok(p) => p,
        Err(_) => {
            return apply_security_headers(
                Error(StatusCode::TOO_MANY_REQUESTS, "request_capacity").into_response(),
                s.secure,
                false,
            );
        }
    };
    let (site, client) = match site(&s, req.headers()) {
        Ok(found) => found,
        Err(code) => {
            return apply_security_headers(
                Error(StatusCode::FORBIDDEN, code).into_response(),
                s.secure,
                false,
            );
        }
    };
    // Opaque origins cannot identify a trusted page.
    if req.headers().get("origin").is_some_and(|v| v == "null") {
        return apply_security_headers(
            Error(StatusCode::FORBIDDEN, "opaque_origin_disabled").into_response(),
            s.secure,
            site.public,
        );
    }
    // Pages, API and WebSocket share one origin: a browser request must come from it.
    if let Some(origin) = req.headers().get("origin")
        && !origin
            .to_str()
            .is_ok_and(|origin| origin.eq_ignore_ascii_case(&site.origin))
    {
        return apply_security_headers(
            Error(StatusCode::FORBIDDEN, "origin_not_allowed").into_response(),
            s.secure,
            site.public,
        );
    }
    // A link from another site may open a page (top-level GET navigation, which carries no
    // SameSite=Strict cookie); every other cross-site request is refused.
    let navigation = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD
    ) && req
        .headers()
        .get("sec-fetch-mode")
        .is_some_and(|v| v == "navigate")
        && req
            .headers()
            .get("sec-fetch-dest")
            .is_some_and(|v| v == "document")
        && !req.uri().path().starts_with("/api/");
    if !navigation
        && req
            .headers()
            .get("sec-fetch-site")
            .is_some_and(|v| v == "cross-site")
    {
        return apply_security_headers(
            Error(StatusCode::FORBIDDEN, "cross_site_denied").into_response(),
            s.secure,
            site.public,
        );
    }
    if let Some(ip) = client {
        let peer_ip = req
            .extensions()
            .get::<ConnectInfo<std::net::SocketAddr>>()
            .map(|peer| peer.0.ip());
        if let Some(peer_ip) = peer_ip {
            req.extensions_mut().insert(RealPeer(peer_ip));
        }
        req.extensions_mut()
            .insert(ConnectInfo(std::net::SocketAddr::new(ip, 0)));
    }
    let public = site.public;
    req.extensions_mut().insert(site);
    let timeout = if req.uri().path().starts_with("/api/v1/uploads/") {
        150
    } else {
        30
    };
    let mut response =
        match tokio::time::timeout(std::time::Duration::from_secs(timeout), next.run(req)).await {
            Ok(r) => r,
            Err(_) => Error(StatusCode::REQUEST_TIMEOUT, "request_timeout").into_response(),
        };
    if (response.status().is_client_error() || response.status().is_server_error())
        && !response
            .headers()
            .get("content-type")
            .is_some_and(|v| v == "application/json")
    {
        response = Error(response.status(), "invalid_request").into_response();
    }
    apply_security_headers(response, s.secure, public)
}
pub(crate) fn valid_host(s: &App, host: &str) -> bool {
    let Ok(origin) = url::Url::parse(&s.origin) else {
        return false;
    };
    let Some(name) = origin.host_str() else {
        return false;
    };
    let Some(port) = origin.port_or_known_default() else {
        return false;
    };
    let configured = origin.as_str().split_once("://").unwrap().1;
    let configured = configured.trim_end_matches('/');
    if host.eq_ignore_ascii_case(configured) {
        return true;
    }
    if matches!(name, "localhost" | "127.0.0.1" | "[::1]") {
        return [
            format!("localhost:{port}"),
            format!("127.0.0.1:{port}"),
            format!("[::1]:{port}"),
        ]
        .iter()
        .any(|v| host.eq_ignore_ascii_case(v));
    }
    false
}

pub async fn rate(s: &App, key: String, max: i32) -> Result<()> {
    let n:i32=sqlx::query_scalar("INSERT INTO rate_limits(key) VALUES($1) ON CONFLICT(key) DO UPDATE SET count=CASE WHEN rate_limits.window_start<now()-interval '15 minutes' THEN 1 ELSE LEAST(rate_limits.count+1,100000) END,window_start=CASE WHEN rate_limits.window_start<now()-interval '15 minutes' THEN now() ELSE rate_limits.window_start END RETURNING count").bind(key).fetch_one(&s.db).await?;
    if n > max {
        return Err(Error(StatusCode::TOO_MANY_REQUESTS, "rate_limited"));
    }
    Ok(())
}
/// Record one failed login under a throttle key with progressive backoff capped at 60s
/// (never a permanent lockout): 1s, 2s, 4s, … 60s.
async fn record_login_failure(s: &App, key: &str) -> Result<()> {
    sqlx::query("INSERT INTO login_failures(key,failures,next_attempt) VALUES($1,1,now()+interval '1 second') ON CONFLICT(key) DO UPDATE SET failures=CASE WHEN login_failures.updated_at<now()-interval '15 minutes' THEN 1 ELSE LEAST(login_failures.failures+1,100000) END,next_attempt=now()+LEAST(power(2,LEAST(login_failures.failures,6)),60)*interval '1 second',updated_at=now()")
        .bind(key).execute(&s.db).await?;
    Ok(())
}
#[derive(Deserialize)]
pub struct Login {
    username: String,
    password: String,
    #[serde(default)]
    mobile: bool,
    #[serde(default)]
    local_file: bool,
}
pub async fn login(
    State(s): State<App>,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    axum::Extension(site): axum::Extension<crate::web::Site>,
    peer: Option<axum::Extension<RealPeer>>,
    headers: HeaderMap,
    Json(c): Json<Login>,
) -> Result<Response> {
    // Malformed usernames are refused before any throttle row is written.
    let Ok(username) = username(&c.username) else {
        return Err(Error::auth());
    };
    if c.password.len() > 1024 {
        return Err(Error::auth());
    }
    if c.local_file {
        return Err(Error::bad("opaque_origin_disabled"));
    }
    let failure_key = format!("{}:{}", addr.ip(), hash(&username));
    let attempt_key = format!("login-pair:{failure_key}");
    let account_key = format!("login-account:{}", hash(&username));
    rate(&s, attempt_key.clone(), 50).await?;
    // The per-account budget exists from the first attempt, whether or not the user does.
    sqlx::query("INSERT INTO login_failures(key,failures,next_attempt) VALUES($1,0,now()) ON CONFLICT(key) DO NOTHING")
        .bind(&account_key).execute(&s.db).await?;
    let delayed: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM login_failures WHERE key IN ($1,$2) AND next_attempt>now())",
    )
    .bind(&failure_key)
    .bind(&account_key)
    .fetch_one(&s.db)
    .await?;
    if delayed {
        return Err(Error(StatusCode::TOO_MANY_REQUESTS, "login_retry_later"));
    }
    if c.mobile && (headers.contains_key("origin") || headers.contains_key("sec-fetch-site")) {
        return Err(Error::bad("browser_requires_cookie"));
    }
    let token_mode = c.mobile;
    let row = sqlx::query("SELECT id,password_hash FROM users WHERE username=$1 AND NOT disabled AND account_type='user'")
        .bind(username)
        .fetch_optional(&s.db)
        .await?;
    let ph = row.as_ref().map(|r| r.get::<String, _>("password_hash"));
    let permit = s
        .hashes
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error(StatusCode::TOO_MANY_REQUESTS, "password_capacity"))?;
    let ph_for_verify = ph.clone();
    let password_for_verify = c.password.clone();
    let verified = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        verify_or_dummy(&password_for_verify, ph_for_verify.as_deref())
    })
    .await
    .map_err(|_| Error::unavailable())?;
    if !verified {
        record_login_failure(&s, &failure_key).await?;
        record_login_failure(&s, &account_key).await?;
        tracing::warn!(client_ip=%addr.ip(), real_peer=?peer.as_ref().map(|axum::Extension(p)| p.0), "login rejected");
        return Err(Error::auth());
    }
    // Transparent upgrade: a verified PHC below the parameter floor is rehashed now and
    // stored best-effort after the session transaction commits (guarded by the old hash).
    let stored_hash = ph.unwrap_or_default();
    let rehash: Option<String> = if phc_params_below_floor(&stored_hash) {
        match s.hashes.clone().try_acquire_owned() {
            Ok(permit) => {
                let password = c.password.clone();
                tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    hash_password_blocking(&password)
                })
                .await
                .ok()
                .flatten()
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let row = row.ok_or_else(Error::auth)?;
    let id: Uuid = row.get("id");
    let mut tx = s.db.begin().await?;
    let current=sqlx::query("SELECT password_hash,account_type,must_change_password,disabled FROM users WHERE id=$1 FOR UPDATE").bind(id).fetch_one(&mut *tx).await?;
    if current.get::<String, _>("password_hash") != row.get::<String, _>("password_hash")
        || current.get::<bool, _>("disabled")
        || current.get::<String, _>("account_type") != "user"
    {
        return Err(Error::auth());
    }
    let kind: String = current.get("account_type");
    let expires: i64 = if current.get::<bool, _>("must_change_password") {
        900
    } else {
        SESSION_SECONDS
    };
    let raw = token();
    let csrf = csrf_for(&raw);
    sqlx::query("DELETE FROM login_failures WHERE key=$1")
        .bind(&failure_key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM login_failures WHERE key=$1")
        .bind(&account_key)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM rate_limits WHERE key=$1")
        .bind(attempt_key)
        .execute(&mut *tx)
        .await?;
    // Bound active credentials per user; preserve at most nine prior sessions.
    sqlx::query("DELETE FROM sessions WHERE user_id=$1 AND (expires_at<=now() OR token_hash IN(SELECT token_hash FROM sessions WHERE user_id=$1 ORDER BY expires_at DESC,token_hash DESC OFFSET 9))").bind(id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO sessions VALUES($1,$2,$3,now()+$4*interval '1 second')")
        .bind(hash(&raw))
        .bind(id)
        .bind(hash(&csrf))
        .bind(expires)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Some(new_hash) = &rehash {
        let _ = sqlx::query("UPDATE users SET password_hash=$1 WHERE id=$2 AND password_hash=$3")
            .bind(new_hash)
            .bind(id)
            .bind(&stored_hash)
            .execute(&s.db)
            .await;
    }
    let mut body = json!({"account_type":kind,"must_change_password":current.get::<bool,_>("must_change_password"),"expires_in":expires});
    if token_mode {
        body["token"] = json!(raw);
    } else {
        body["csrf_token"] = json!(csrf);
    }
    let secure = s.secure || site.public;
    let mut r = Json(body).into_response();
    if !token_mode {
        r.headers_mut().insert(
            "set-cookie",
            format!(
                "drive_session={raw}; Path=/; HttpOnly; SameSite=Strict; Max-Age={expires}{}",
                if secure { "; Secure" } else { "" }
            )
            .parse()
            .unwrap(),
        );
        // Clear the old API-only cookie to prevent duplicate credentials.
        r.headers_mut().append(
            "set-cookie",
            format!(
                "drive_session=; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age=0{}",
                if secure { "; Secure" } else { "" }
            )
            .parse()
            .unwrap(),
        );
    }
    Ok(r)
}
pub async fn logout(
    State(s): State<App>,
    axum::Extension(site): axum::Extension<crate::web::Site>,
    u: Principal,
) -> Result<Response> {
    let secure = s.secure || site.public;
    sqlx::query("DELETE FROM sessions WHERE token_hash=$1")
        .bind(u.session)
        .execute(&s.db)
        .await?;
    let mut r = StatusCode::NO_CONTENT.into_response();
    r.headers_mut().insert(
        "set-cookie",
        format!(
            "drive_session=; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age=0{}",
            if secure { "; Secure" } else { "" }
        )
        .parse()
        .unwrap(),
    );
    r.headers_mut().append(
        "set-cookie",
        format!(
            "drive_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{}",
            if secure { "; Secure" } else { "" }
        )
        .parse()
        .unwrap(),
    );
    Ok(r)
}
pub async fn me(State(s): State<App>, u: Principal, headers: HeaderMap) -> Result<Json<Value>> {
    let (username, display_name, avatar_color): (String, Option<String>, String) =
        sqlx::query_as("SELECT username, display_name, avatar_color FROM users WHERE id=$1")
            .bind(u.id)
            .fetch_one(&s.db)
            .await?;
    let session=sqlx::query("SELECT csrf_hash,extract(epoch FROM expires_at)::bigint AS expires_at FROM sessions WHERE token_hash=$1 AND expires_at>now()")
        .bind(&u.session).fetch_optional(&s.db).await?.ok_or_else(Error::auth)?;
    let mut body = json!({"id":u.id,"username":username,"display_name":display_name,"avatar_color":avatar_color,"account_type":u.account_type,"must_change_password":u.must_change_password,"expires_at":session.get::<i64,_>("expires_at")});
    if let Some(raw) = cookie_session(&headers)? {
        let csrf = csrf_for(raw);
        if !ct_eq_hex(&hash(&csrf), &session.get::<String, _>("csrf_hash")) {
            return Err(Error::auth());
        }
        // The cookie stays HttpOnly. This non-authenticating token restores CSRF protection after reload.
        body["csrf_token"] = csrf.into();
    }
    Ok(Json(body))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProfileUpdate {
    display_name: Option<String>,
    avatar_color: String,
}
pub async fn update_profile(
    State(s): State<App>,
    u: User,
    Json(profile): Json<ProfileUpdate>,
) -> Result<Json<Value>> {
    let name = profile
        .display_name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    if name.is_some_and(|name| name.chars().count() > 48 || name.chars().any(char::is_control)) {
        return Err(Error::bad("invalid_display_name"));
    }
    if !matches!(
        profile.avatar_color.as_str(),
        "blue" | "teal" | "plum" | "rose" | "slate"
    ) {
        return Err(Error::bad("invalid_avatar_color"));
    }
    sqlx::query("UPDATE public.users SET display_name=$1, avatar_color=$2 WHERE id=$3")
        .bind(name)
        .bind(&profile.avatar_color)
        .bind(u.id)
        .execute(&s.db)
        .await?;
    Ok(Json(
        json!({"display_name":name,"avatar_color":profile.avatar_color}),
    ))
}
#[derive(Deserialize)]
pub struct PasswordChange {
    current_password: String,
    new_password: String,
}
pub async fn change_password(
    State(s): State<App>,
    axum::Extension(site): axum::Extension<crate::web::Site>,
    u: Principal,
    Json(c): Json<PasswordChange>,
) -> Result<Response> {
    rate(&s, format!("change-password:{}", u.id), 10).await?;
    if c.current_password.len() > 1024 || c.current_password == c.new_password {
        return Err(Error::bad("invalid_password_change"));
    }
    let username: String = sqlx::query_scalar("SELECT username FROM users WHERE id=$1")
        .bind(u.id)
        .fetch_one(&s.db)
        .await?;
    validate_password_for(&username, &c.new_password)?;
    let new = password_hash(&s, c.new_password).await?;
    let mut tx = s.db.begin().await?;
    let old_row =
        sqlx::query("SELECT password_hash,disabled,account_type FROM users WHERE id=$1 FOR UPDATE")
            .bind(u.id)
            .fetch_one(&mut *tx)
            .await?;
    if old_row.get::<bool, _>("disabled") || old_row.get::<String, _>("account_type") != "user" {
        return Err(Error::auth());
    }
    let old: String = old_row.get("password_hash");
    let permit = s
        .hashes
        .clone()
        .try_acquire_owned()
        .map_err(|_| Error::unavailable())?;
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        verify_or_dummy(&c.current_password, Some(&old))
    })
    .await
    .map_err(|_| Error::unavailable())?;
    if !valid {
        return Err(Error::auth());
    }
    sqlx::query("UPDATE users SET password_hash=$1,must_change_password=false WHERE id=$2")
        .bind(new)
        .bind(u.id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM sessions WHERE user_id=$1")
        .bind(u.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // Every session was revoked above; expire the browser cookies exactly like logout.
    let secure = s.secure || site.public;
    let mut r = StatusCode::NO_CONTENT.into_response();
    r.headers_mut().insert(
        "set-cookie",
        format!(
            "drive_session=; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age=0{}",
            if secure { "; Secure" } else { "" }
        )
        .parse()
        .unwrap(),
    );
    r.headers_mut().append(
        "set-cookie",
        format!(
            "drive_session=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0{}",
            if secure { "; Secure" } else { "" }
        )
        .parse()
        .unwrap(),
    );
    Ok(r)
}
#[cfg(test)]
mod tests {
    #[test]
    fn password_policy_requires_twelve_characters_and_rejects_trivial_secrets() {
        assert!(super::validate_password("áéíóúabcdefg").is_ok());
        // 13 bytes but only 8 characters.
        assert!(super::validate_password("áéíóúabc").is_err());
        assert!(super::validate_password("shortpassword").is_ok());
        assert!(super::validate_password("aaaaaaaaaaaa").is_err());
        assert!(super::validate_password(&"a".repeat(1025)).is_err());
        assert!(super::validate_password_for("longusername1", "LONGUSERNAME1").is_err());
        assert!(super::validate_password_for("longusername1", "a strong password").is_ok());
    }

    #[test]
    fn argon2_floor_dummy_and_constant_time_compare() {
        let phc = super::hash_password_blocking("correct horse battery staple").unwrap();
        assert!(phc.contains("m=19456,t=2,p=1"), "{phc}");
        assert!(!super::phc_params_below_floor(&phc));
        assert!(super::phc_params_below_floor(
            "$argon2id$v=19$m=4096,t=1,p=1$c2FsdA$AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
        ));
        assert!(super::verify_or_dummy(
            "correct horse battery staple",
            Some(&phc)
        ));
        assert!(!super::verify_or_dummy("wrong horse", Some(&phc)));
        // Malformed or missing PHC still costs one Argon2 operation and returns false.
        assert!(!super::verify_or_dummy(
            "correct horse battery staple",
            Some("not-a-phc")
        ));
        assert!(!super::verify_or_dummy(
            "correct horse battery staple",
            None
        ));
        assert!(super::ct_eq_hex(&"ab".repeat(32), &"ab".repeat(32)));
        assert!(!super::ct_eq_hex(&"ab".repeat(32), &"ac".repeat(32)));
        assert!(!super::ct_eq_hex("abcd", "abcdef"));
        assert!(!super::ct_eq_hex("zz", "zz"));
    }

    #[test]
    fn account_names() {
        assert_eq!(super::username(" Alice ").unwrap(), "alice");
        for name in [
            "a", "a@b", "a/b", "a b", "", "con", "aux.txt", "COM1", "santi.",
        ] {
            assert!(super::username(name).is_err());
        }
    }
}
