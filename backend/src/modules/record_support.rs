use crate::error::{Error, Result};
use axum::{
    Json,
    extract::rejection::JsonRejection,
    http::{HeaderMap, StatusCode},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};
use time::{OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use uuid::Uuid;
#[derive(Deserialize)]
pub(super) struct ListQuery {
    q: Option<String>,
    cursor: Option<String>,
    pub(super) limit: Option<String>,
}

pub(super) struct ListOptions {
    pub(super) pattern: Option<String>,
    pub(super) before_time: Option<OffsetDateTime>,
    pub(super) before_id: Option<Uuid>,
    pub(super) limit: i64,
}

impl ListQuery {
    pub(super) fn options(self) -> Result<ListOptions> {
        let limit = self
            .limit
            .as_deref()
            .unwrap_or("50")
            .parse()
            .map_err(|_| Error::bad("invalid_limit"))?;
        if !(1..=100).contains(&limit) {
            return Err(Error::bad("invalid_limit"));
        }

        let pattern = self
            .q
            .as_deref()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(search_pattern)
            .transpose()?;
        let (before_time, before_id) = match self.cursor {
            Some(cursor) => {
                let invalid = || Error::bad("invalid_cursor");
                let (date, id) = cursor.split_once('|').ok_or_else(invalid)?;
                let date = parse_date(date).ok_or_else(invalid)?;
                let id = Uuid::parse_str(id).map_err(|_| invalid())?;
                (Some(date), Some(id))
            }
            None => (None, None),
        };
        Ok(ListOptions {
            pattern,
            before_time,
            before_id,
            limit,
        })
    }
}

#[derive(Serialize)]
pub(super) struct Page<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

pub(super) fn page<T>(
    mut items: Vec<T>,
    limit: i64,
    key: impl Fn(&T) -> (OffsetDateTime, Uuid),
) -> Result<Json<Page<T>>> {
    let has_more = items.len() > limit as usize;
    items.truncate(limit as usize);
    let next_cursor = items
        .last()
        .filter(|_| has_more)
        .map(|item| {
            let (date, id) = key(item);
            date.format(&Rfc3339)
                .map(|date| format!("{date}|{id}"))
                .map_err(|_| Error::unavailable())
        })
        .transpose()?;
    Ok(Json(Page { items, next_cursor }))
}

pub(super) fn search_pattern(q: &str) -> Result<String> {
    if q.chars().count() > 200 || q.contains('\0') {
        return Err(Error::bad("invalid_search"));
    }
    let mut pattern = String::from("%");
    for character in q.chars() {
        if matches!(character, '!' | '%' | '_') {
            pattern.push('!');
        }
        pattern.push(character);
    }
    pattern.push('%');
    Ok(pattern)
}

pub(super) fn validate_title(title: &str) -> Result<&str> {
    let title = title.trim();
    if !(1..=200).contains(&title.chars().count()) || title.contains('\0') {
        return Err(Error::bad("invalid_title"));
    }
    Ok(title)
}

pub(super) fn parse_date(value: &str) -> Option<OffsetDateTime> {
    let date = OffsetDateTime::parse(value, &Rfc3339)
        .ok()?
        .checked_to_offset(UtcOffset::UTC)?;
    (0..=9999).contains(&date.year()).then_some(date)
}

pub(super) fn id_from_path(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|_| Error::bad("invalid_id"))
}

pub(super) fn required_revision(revision: Option<OffsetDateTime>) -> Result<OffsetDateTime> {
    revision.ok_or_else(|| Error::bad("missing_revision"))
}

pub(super) fn revision_query(value: Option<&str>) -> Result<OffsetDateTime> {
    let value = value.ok_or_else(|| Error::bad("missing_revision"))?;
    parse_date(value).ok_or_else(|| Error::bad("invalid_revision"))
}

pub(super) async fn owned_or_conflict(
    db: &PgPool,
    sql: &'static str,
    owner: Uuid,
    id: Uuid,
    conflict_code: &'static str,
) -> Error {
    match sqlx::query_scalar::<_, bool>(sql)
        .bind(owner)
        .bind(id)
        .fetch_one(db)
        .await
    {
        Ok(true) => Error::conflict(conflict_code),
        Ok(false) => Error::denied(),
        Err(error) => error.into(),
    }
}

pub(super) fn idempotency_key(headers: &HeaderMap) -> Result<String> {
    let key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| Error::bad("idempotency_key_required"))?;
    if key.is_empty() || key.chars().count() > 128 || key.chars().any(char::is_control) {
        return Err(Error::bad("invalid_idempotency_key"));
    }
    Ok(key.to_owned())
}

pub(super) fn fingerprint(scope: &str, parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(scope.as_bytes());
    for part in parts {
        hash.update(b"\0");
        hash.update(part.as_bytes());
    }
    hex::encode(hash.finalize())
}

pub(super) async fn idempotent_replay(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    key: &str,
    fingerprint: &str,
) -> Result<Option<serde_json::Value>> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("idem-records:{user_id}:{key}"))
        .execute(&mut **tx)
        .await?;
    let row = sqlx::query("SELECT fingerprint,result FROM idempotency WHERE user_id=$1 AND key=$2")
        .bind(user_id)
        .bind(key)
        .fetch_optional(&mut **tx)
        .await?;
    match row {
        Some(row) if row.get::<String, _>("fingerprint") == fingerprint => {
            Ok(Some(row.get("result")))
        }
        Some(_) => Err(Error::conflict("idempotency_key_reused")),
        None => Ok(None),
    }
}

pub(super) async fn remember_idempotent(
    tx: &mut Transaction<'_, Postgres>,
    user_id: Uuid,
    key: &str,
    fingerprint: &str,
    result: &serde_json::Value,
) -> Result<()> {
    sqlx::query("INSERT INTO idempotency(user_id,key,fingerprint,result) VALUES($1,$2,$3,$4)")
        .bind(user_id)
        .bind(key)
        .bind(fingerprint)
        .bind(result)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub(super) fn body<T>(value: std::result::Result<Json<T>, JsonRejection>) -> Result<T> {
    value
        .map(|Json(value)| value)
        .map_err(|rejection| match rejection.status() {
            StatusCode::PAYLOAD_TOO_LARGE => {
                Error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
            }
            StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                Error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "json_required")
            }
            _ => Error::bad("invalid_json"),
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn revision_is_mandatory_and_must_parse() {
        assert_eq!(required_revision(None).unwrap_err().1, "missing_revision");
        assert_eq!(revision_query(None).unwrap_err().1, "missing_revision");
        assert_eq!(
            revision_query(Some("ayer")).unwrap_err().1,
            "invalid_revision"
        );
        assert!(revision_query(Some("2026-01-02T03:04:05Z")).is_ok());
    }

    #[test]
    fn idempotency_key_is_mandatory_and_bounded() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            idempotency_key(&headers).unwrap_err().1,
            "idempotency_key_required"
        );
        headers.insert("idempotency-key", HeaderValue::from_static(""));
        assert_eq!(
            idempotency_key(&headers).unwrap_err().1,
            "invalid_idempotency_key"
        );
        headers.insert(
            "idempotency-key",
            HeaderValue::from_str(&"k".repeat(129)).unwrap(),
        );
        assert_eq!(
            idempotency_key(&headers).unwrap_err().1,
            "invalid_idempotency_key"
        );
        headers.insert("idempotency-key", HeaderValue::from_static("abc-123"));
        assert_eq!(idempotency_key(&headers).unwrap(), "abc-123");
    }

    #[test]
    fn fingerprint_depends_on_scope_and_payload() {
        let a = fingerprint("notes:create", &["Idea", "texto"]);
        assert_eq!(a, fingerprint("notes:create", &["Idea", "texto"]));
        assert_ne!(a, fingerprint("notes:create", &["Idea", "otro"]));
        assert_ne!(a, fingerprint("tasks:create", &["Idea", "texto"]));
        assert_ne!(
            fingerprint("notes:create", &["ab", "c"]),
            fingerprint("notes:create", &["a", "bc"])
        );
    }
}
