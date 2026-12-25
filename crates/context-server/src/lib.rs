use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use std::sync::atomic::{AtomicU64, Ordering};
use tcrs_core::{Actor, Result, clean, error};
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use uuid::Uuid;

pub static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

pub fn max_connections() -> u32 {
    parse_max_connections(std::env::var("DATABASE_MAX_CONNECTIONS").ok().as_deref())
}

fn parse_max_connections(raw: Option<&str>) -> u32 {
    raw.and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|n| (1..=100).contains(n))
        .unwrap_or(20)
}

struct JsonVisitor(Map<String, Value>);
impl JsonVisitor {
    fn sensitive(name: &str) -> bool {
        matches!(
            name.to_ascii_lowercase().as_str(),
            "authorization" | "api_key" | "key" | "pepper" | "token" | "password" | "secret"
        )
    }
    fn insert_name(&mut self, name: &str, value: Value) {
        let val = if Self::sensitive(name) {
            Value::String("[REDACTED]".into())
        } else {
            value
        };
        self.0.insert(name.to_owned(), val);
    }
    fn insert(&mut self, field: &Field, value: Value) {
        self.insert_name(field.name(), value);
    }
}
impl Visit for JsonVisitor {
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, json!(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, json!(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, json!(value));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, json!(value));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.insert(field, json!(format!("{value:?}")));
    }
}

struct JsonSubscriber {
    next_id: AtomicU64,
    max_level: Level,
}
impl Subscriber for JsonSubscriber {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= self.max_level
            && (metadata.target().starts_with("context_server")
                || metadata.target().starts_with("tcrs_core"))
    }
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(self.next_id.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &Event<'_>) {
        let meta = event.metadata();
        if !self.enabled(meta) {
            return;
        }
        let mut fields = Map::new();
        fields.insert("ts".into(), json!(Utc::now().to_rfc3339()));
        fields.insert("level".into(), json!(meta.level().as_str()));
        fields.insert("target".into(), json!(meta.target()));
        let mut visitor = JsonVisitor(fields);
        event.record(&mut visitor);
        eprintln!("{}", Value::Object(visitor.0));
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

pub fn init_logging() {
    let max_level = match std::env::var("HUGINN_LOG_LEVEL")
        .unwrap_or_else(|_| "INFO".into())
        .to_ascii_uppercase()
        .as_str()
    {
        "ERROR" => Level::ERROR,
        "WARN" => Level::WARN,
        "DEBUG" => Level::DEBUG,
        "TRACE" => Level::TRACE,
        _ => Level::INFO,
    };
    let _ = tracing::subscriber::set_global_default(JsonSubscriber {
        next_id: AtomicU64::new(1),
        max_level,
    });
}

pub fn pepper() -> Option<String> {
    std::env::var("SERVER_PEPPER")
        .ok()
        .filter(|s| s.trim().len() >= 32)
}
fn digest(pepper: &str, key: &str) -> Vec<u8> {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(pepper.as_bytes()).expect("HMAC accepts any key length");
    mac.update(key.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

pub async fn bootstrap(
    db: &PgPool,
    pepper: &str,
    slug: &str,
    external: &str,
    mut name: String,
    role: &str,
) -> Result<String> {
    clean(&mut name, 80)?;
    if !matches!(role, "ADMIN" | "MEMBER" | "READONLY")
        || !(3..=64).contains(&slug.len())
        || slug.starts_with('-')
        || slug.ends_with('-')
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || external.trim().is_empty()
        || external.chars().count() > 64
        || external.chars().any(char::is_control)
        || pepper.trim().len() < 32
    {
        return Err(error(400, "INVALID_INPUT"));
    }
    let mut tx = db.begin().await?;
    sqlx::query(
        "INSERT INTO projects(slug,name,server_epoch) VALUES($1,$1,$2) ON CONFLICT(slug) DO
         NOTHING",
    )
    .bind(slug)
    .bind(format!("ep_{}", Uuid::new_v4()))
    .execute(&mut *tx)
    .await?;
    let project: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE slug=$1 FOR NO KEY UPDATE")
            .bind(slug)
            .fetch_one(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO members(external_key,display_name) VALUES($1,$2) ON CONFLICT(external_key)
         DO NOTHING",
    )
    .bind(external)
    .bind(&name)
    .execute(&mut *tx)
    .await?;
    let member: Uuid =
        sqlx::query_scalar("SELECT id FROM members WHERE external_key=$1 AND display_name=$2")
            .bind(external)
            .bind(name)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| error(409, "MEMBER_NAME_MISMATCH"))?;
    let created = sqlx::query(
        "INSERT INTO project_members(project_id,member_id,role) VALUES($1,$2,$3) ON CONFLICT DO
         NOTHING",
    )
    .bind(project)
    .bind(member)
    .bind(role)
    .execute(&mut *tx)
    .await?;
    if created.rows_affected() == 0 {
        return Err(error(409, "ALREADY_BOOTSTRAPPED"));
    }
    let prefix = hex::encode(rand::random::<[u8; 4]>());
    let raw = format!(
        "tcrs_live_{prefix}_{}",
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
    );
    sqlx::query(
        "INSERT INTO api_credentials(project_id,member_id,label,key_prefix,key_hmac)
         VALUES($1,$2,'bootstrap',$3,$4)",
    )
    .bind(project)
    .bind(member)
    .bind(prefix)
    .bind(digest(pepper, &raw))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(raw)
}

pub async fn authenticate(db: &PgPool, pepper: &str, key: &str) -> Result<Actor> {
    sqlx::query_as(
        "SELECT p.id AS project,p.slug,m.id AS member,pm.role FROM api_credentials c
         JOIN project_members pm USING(project_id,member_id)
         JOIN projects p ON p.id=c.project_id JOIN members m ON m.id=c.member_id
         WHERE c.key_hmac=$1 AND m.is_active AND c.revoked_at IS NULL AND (c.expires_at IS NULL
         OR c.expires_at>now())",
    )
    .bind(digest(pepper, key))
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error(401, "UNAUTHORIZED"))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hmac_vector() {
        assert_eq!(
            hex::encode(digest(&"\x0b".repeat(20), "Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
    #[test]
    fn pool_size_parsing() {
        assert_eq!(parse_max_connections(None), 20);
        assert_eq!(parse_max_connections(Some("12")), 12);
        assert_eq!(parse_max_connections(Some("0")), 20);
        assert_eq!(parse_max_connections(Some("101")), 20);
        assert_eq!(parse_max_connections(Some("abc")), 20);
    }
    #[test]
    fn sensitive_log_fields_are_redacted() {
        let mut visitor = JsonVisitor(Map::new());
        visitor.insert_name("Authorization", json!("Bearer secret-token"));
        visitor.insert_name("pepper", json!("super-secret"));
        visitor.insert_name("project", json!("tcrs-main"));
        assert_eq!(visitor.0["Authorization"], json!("[REDACTED]"));
        assert_eq!(visitor.0["pepper"], json!("[REDACTED]"));
        assert_eq!(visitor.0["project"], json!("tcrs-main"));
    }
}
