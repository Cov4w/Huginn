use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::Utc;
use hmac::{Hmac, KeyInit, Mac};
use serde_json::{Map, Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tcrs_core::{Actor, Result, clean, error};
use tracing::{
    Event, Level, Metadata, Subscriber,
    field::{Field, Visit},
    span::{Attributes, Id, Record},
};
use uuid::Uuid;

pub mod oauth;
pub mod stats;
pub mod webhook;

pub static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

/// Verify that all embedded migrations are applied with `success = true` and matching checksums.
/// Used when `HUGINN_SKIP_MIGRATIONS=true` under a non-owner DML-only database role.
pub async fn verify_migrations_applied(db: &PgPool) -> std::result::Result<(), String> {
    let rows: Vec<(i64, bool, Vec<u8>)> =
        sqlx::query_as("SELECT version, success, checksum FROM _sqlx_migrations")
            .fetch_all(db)
            .await
            .map_err(|e| format!("failed to read _sqlx_migrations: {e}"))?;
    let applied: HashMap<i64, (bool, Vec<u8>)> =
        rows.into_iter().map(|(v, s, c)| (v, (s, c))).collect();
    for m in MIGRATIONS.iter() {
        match applied.get(&m.version) {
            Some((true, cs)) if cs.as_slice() == m.checksum.as_ref() => {}
            Some((false, _)) => {
                return Err(format!("migration {} is marked failed", m.version));
            }
            Some((true, _)) => {
                return Err(format!("migration {} checksum mismatch", m.version));
            }
            None => {
                return Err(format!(
                    "migration {} ({}) has not been applied; run tcrs-admin migrate first",
                    m.version, m.description
                ));
            }
        }
    }
    Ok(())
}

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

pub fn allowed_origins() -> HashSet<String> {
    parse_allowed_origins(std::env::var("HUGINN_ALLOWED_ORIGINS").ok().as_deref())
}

fn parse_allowed_origins(raw: Option<&str>) -> HashSet<String> {
    raw.map(|s| {
        s.split(',')
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    })
    .unwrap_or_default()
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

struct LimiterState {
    buckets: HashMap<(Uuid, bool), Bucket>,
    last_prune: Instant,
}

pub struct RateLimiter {
    state: Mutex<LimiterState>,
    read_cap: f64,
    write_cap: f64,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::with_bursts(20.0, 5.0)
    }

    pub fn with_bursts(read_cap: f64, write_cap: f64) -> Self {
        Self {
            state: Mutex::new(LimiterState {
                buckets: HashMap::new(),
                last_prune: Instant::now(),
            }),
            read_cap,
            write_cap,
        }
    }

    /// Per-API-key token bucket:
    /// - read:  60 req/min (1.0/s), burst 20
    /// - write: 20 req/min (1/3/s), burst 5
    pub fn check(&self, credential_id: Uuid, is_write: bool) -> std::result::Result<(), u64> {
        self.check_at(credential_id, is_write, Instant::now())
    }

    fn check_at(
        &self,
        credential_id: Uuid,
        is_write: bool,
        now: Instant,
    ) -> std::result::Result<(), u64> {
        const MAX_BUCKETS: usize = 10_000;
        let (cap, rate) = if is_write {
            (self.write_cap, 20.0_f64 / 60.0_f64)
        } else {
            (self.read_cap, 1.0_f64)
        };
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.buckets.len() >= MAX_BUCKETS
            && now.saturating_duration_since(st.last_prune) >= Duration::from_secs(60)
        {
            let stale = Duration::from_secs(300);
            st.buckets
                .retain(|_, b| now.saturating_duration_since(b.last) < stale);
            st.last_prune = now;
        }
        let key = (credential_id, is_write);
        if !st.buckets.contains_key(&key) && st.buckets.len() >= MAX_BUCKETS {
            return Err(1);
        }
        let b = st.buckets.entry(key).or_insert_with(|| Bucket {
            tokens: cap,
            last: now,
        });
        let elapsed = now.saturating_duration_since(b.last).as_secs_f64();
        b.tokens = (b.tokens + elapsed * rate).min(cap);
        b.last = now;
        if b.tokens >= 1.0 {
            b.tokens -= 1.0;
            Ok(())
        } else {
            let wait = ((1.0 - b.tokens) / rate).ceil().max(1.0) as u64;
            Err(wait)
        }
    }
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
        || external.starts_with("gh:")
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

fn generate_raw_key() -> (String, String) {
    let prefix = hex::encode(rand::random::<[u8; 4]>());
    let raw = format!(
        "tcrs_live_{prefix}_{}",
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
    );
    (prefix, raw)
}

pub async fn issue_key(
    db: &PgPool,
    pepper: &str,
    slug: &str,
    external: &str,
    mut label: String,
    expires_days: Option<i32>,
) -> Result<String> {
    clean(&mut label, 80)?;
    if pepper.trim().len() < 32 || expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
        return Err(error(400, "INVALID_INPUT"));
    }
    let Some((project, member)): Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT pm.project_id, pm.member_id
         FROM project_members pm
         JOIN projects p ON p.id = pm.project_id
         JOIN members m ON m.id = pm.member_id
         WHERE p.slug = $1 AND m.external_key = $2 AND m.is_active",
    )
    .bind(slug)
    .bind(external)
    .fetch_optional(db)
    .await?
    else {
        return Err(error(404, "MEMBER_NOT_FOUND"));
    };
    let (prefix, raw) = generate_raw_key();
    sqlx::query(
        "INSERT INTO api_credentials(project_id,member_id,label,key_prefix,key_hmac,expires_at)
         VALUES($1,$2,$3,$4,$5,CASE WHEN $6::int IS NOT NULL THEN NOW() + make_interval(days => $6) END)",
    )
    .bind(project)
    .bind(member)
    .bind(label)
    .bind(prefix)
    .bind(digest(pepper, &raw))
    .bind(expires_days)
    .execute(db)
    .await?;
    Ok(raw)
}

/// Auto-provisions a GitHub-authenticated member into `slug` (preserving ADMIN if already assigned)
/// and issues a time-limited `tcrs_live_` Bearer token inside the caller's transaction.
pub async fn provision_oauth_token_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    pepper: &str,
    slug: &str,
    external: &str,
    mut display_name: String,
    expires_days: i32,
) -> Result<String> {
    clean(&mut display_name, 80)?;
    if !(3..=64).contains(&slug.len())
        || slug.starts_with('-')
        || slug.ends_with('-')
        || !slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || external.trim().is_empty()
        || external.chars().count() > 64
        || external.chars().any(char::is_control)
        || pepper.trim().len() < 32
        || !(1..=365).contains(&expires_days)
    {
        return Err(error(400, "INVALID_INPUT"));
    }
    sqlx::query(
        "INSERT INTO projects(slug,name,server_epoch) VALUES($1,$1,$2) ON CONFLICT(slug) DO NOTHING",
    )
    .bind(slug)
    .bind(format!("ep_{}", Uuid::new_v4()))
    .execute(&mut **tx)
    .await?;
    let project: Uuid =
        sqlx::query_scalar("SELECT id FROM projects WHERE slug=$1 FOR NO KEY UPDATE")
            .bind(slug)
            .fetch_one(&mut **tx)
            .await?;
    let member: Uuid = sqlx::query_scalar(
        "INSERT INTO members(external_key,display_name) VALUES($1,$2)
         ON CONFLICT(external_key) DO UPDATE SET display_name = EXCLUDED.display_name
         RETURNING id",
    )
    .bind(external)
    .bind(&display_name)
    .fetch_one(&mut **tx)
    .await?;
    sqlx::query(
        "INSERT INTO project_members(project_id,member_id,role) VALUES($1,$2,'MEMBER')
         ON CONFLICT DO NOTHING",
    )
    .bind(project)
    .bind(member)
    .execute(&mut **tx)
    .await?;
    let (prefix, raw) = generate_raw_key();
    sqlx::query(
        "INSERT INTO api_credentials(project_id,member_id,label,key_prefix,key_hmac,expires_at)
         VALUES($1,$2,'github-oauth',$3,$4,NOW() + make_interval(days => $5))",
    )
    .bind(project)
    .bind(member)
    .bind(prefix)
    .bind(digest(pepper, &raw))
    .bind(expires_days)
    .execute(&mut **tx)
    .await?;
    Ok(raw)
}

pub async fn revoke_key(db: &PgPool, slug: &str, key_prefix: &str) -> Result<()> {
    if key_prefix.len() != 8 || !key_prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(error(400, "INVALID_INPUT"));
    }
    let mut tx = db.begin().await?;
    let res = sqlx::query(
        "UPDATE api_credentials c
         SET revoked_at = NOW()
         FROM projects p
         WHERE c.project_id = p.id
           AND p.slug = $1
           AND c.key_prefix = $2
           AND c.revoked_at IS NULL",
    )
    .bind(slug)
    .bind(key_prefix.to_ascii_lowercase())
    .execute(&mut *tx)
    .await?;
    match res.rows_affected() {
        0 => Err(error(404, "CREDENTIAL_NOT_FOUND")),
        1 => {
            tx.commit().await?;
            Ok(())
        }
        _ => {
            tx.rollback().await?;
            Err(error(409, "AMBIGUOUS_KEY_PREFIX"))
        }
    }
}

/// Revoke all active API keys for a member within a single project and delete any
/// unexchanged OAuth authorization codes for that member in the same project lock.
/// Does NOT touch global `members.is_active` so other projects are unaffected.
pub async fn revoke_member_keys(db: &PgPool, slug: &str, external_key: &str) -> Result<(u64, u64)> {
    let mut key = external_key.to_owned();
    clean(&mut key, 64)?;
    let mut tx = db.begin().await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    // Match oauth::token_endpoint lock order (oauth_auth_requests -> projects) to avoid deadlocks.
    let deleted_codes = sqlx::query(
        "DELETE FROM oauth_auth_requests
         WHERE project_slug = $1 AND github_login = $2 AND consumed = FALSE",
    )
    .bind(slug)
    .bind(&key)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let Some(project_id): Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM projects WHERE slug = $1 FOR NO KEY UPDATE")
            .bind(slug)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Err(error(404, "PROJECT_NOT_FOUND"));
    };
    let Some(member_id): Option<Uuid> = sqlx::query_scalar(
        "SELECT pm.member_id
         FROM project_members pm
         JOIN members m ON m.id = pm.member_id
         WHERE pm.project_id = $1 AND m.external_key = $2",
    )
    .bind(project_id)
    .bind(&key)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(error(404, "MEMBER_NOT_FOUND"));
    };
    let revoked_keys = sqlx::query(
        "UPDATE api_credentials
         SET revoked_at = statement_timestamp()
         WHERE project_id = $1 AND member_id = $2 AND revoked_at IS NULL",
    )
    .bind(project_id)
    .bind(member_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    tx.commit().await?;
    Ok((revoked_keys, deleted_codes))
}

/// Zero-downtime rotation: issues a new key immediately and caps existing active keys
/// for that (project, member) to expire within 24 hours (overlap window).
pub async fn rotate_key(
    db: &PgPool,
    pepper: &str,
    slug: &str,
    external: &str,
    mut label: String,
    expires_days: Option<i32>,
) -> Result<String> {
    clean(&mut label, 80)?;
    if pepper.trim().len() < 32 || expires_days.is_some_and(|d| !(1..=3650).contains(&d)) {
        return Err(error(400, "INVALID_INPUT"));
    }
    let mut tx = db.begin().await?;
    let Some((project, member)): Option<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT pm.project_id, pm.member_id
         FROM project_members pm
         JOIN projects p ON p.id = pm.project_id
         JOIN members m ON m.id = pm.member_id
         WHERE p.slug = $1 AND m.external_key = $2 AND m.is_active
         FOR UPDATE OF pm",
    )
    .bind(slug)
    .bind(external)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(error(404, "MEMBER_NOT_FOUND"));
    };
    sqlx::query(
        "UPDATE api_credentials
         SET expires_at = LEAST(COALESCE(expires_at, NOW() + INTERVAL '24 hours'), NOW() + INTERVAL '24 hours')
         WHERE project_id = $1 AND member_id = $2 AND revoked_at IS NULL",
    )
    .bind(project)
    .bind(member)
    .execute(&mut *tx)
    .await?;
    let (prefix, raw) = generate_raw_key();
    sqlx::query(
        "INSERT INTO api_credentials(project_id,member_id,label,key_prefix,key_hmac,expires_at)
         VALUES($1,$2,$3,$4,$5,CASE WHEN $6::int IS NOT NULL THEN NOW() + make_interval(days => $6) END)",
    )
    .bind(project)
    .bind(member)
    .bind(label)
    .bind(prefix)
    .bind(digest(pepper, &raw))
    .bind(expires_days)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(raw)
}

/// Immediately after pg_restore, put all projects into RECONCILING with a fresh server_epoch,
/// incrementing context_version and recording RECOVERY_STATE_CHANGED in the same transaction.
pub async fn recovery_begin_all(db: &PgPool) -> Result<u64> {
    let mut tx = db.begin().await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    let rows: Vec<(Uuid, String, i64)> = sqlx::query_as(
        "SELECT id, recovery_state, context_version
         FROM projects
         ORDER BY id
         FOR NO KEY UPDATE",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (id, old_state, ctx_ver) in &rows {
        let new_epoch = format!("ep_{}", Uuid::new_v4());
        let new_ver = ctx_ver + 1;
        sqlx::query(
            "UPDATE projects
             SET recovery_state = 'RECONCILING',
                 server_epoch = $2,
                 context_version = $3,
                 updated_at = statement_timestamp()
             WHERE id = $1",
        )
        .bind(id)
        .bind(&new_epoch)
        .bind(new_ver)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT INTO task_events(project_id,task_id,actor_member_id,event_type,context_version,payload,created_at)
             VALUES($1,NULL,NULL,'RECOVERY_STATE_CHANGED',$2,$3,statement_timestamp())",
        )
        .bind(id)
        .bind(new_ver)
        .bind(json!({"from": old_state, "to": "RECONCILING", "server_epoch": new_epoch}))
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(rows.len() as u64)
}

pub async fn recovery_complete(db: &PgPool, slug: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    let Some((id, old_state, ctx_ver, epoch)): Option<(Uuid, String, i64, String)> =
        sqlx::query_as(
            "SELECT id, recovery_state, context_version, server_epoch
         FROM projects
         WHERE slug = $1
         FOR NO KEY UPDATE",
        )
        .bind(slug)
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Err(error(404, "PROJECT_NOT_FOUND"));
    };
    let new_ver = ctx_ver + 1;
    sqlx::query(
        "UPDATE projects
         SET recovery_state = 'NORMAL',
             context_version = $2,
             updated_at = statement_timestamp()
         WHERE id = $1",
    )
    .bind(id)
    .bind(new_ver)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO task_events(project_id,task_id,actor_member_id,event_type,context_version,payload,created_at)
         VALUES($1,NULL,NULL,'RECOVERY_STATE_CHANGED',$2,$3,statement_timestamp())",
    )
    .bind(id)
    .bind(new_ver)
    .bind(json!({"from": old_state, "to": "NORMAL", "server_epoch": epoch}))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct AuthRow {
    credential_id: Uuid,
    project: Uuid,
    slug: String,
    member: Uuid,
    role: String,
}

pub async fn authenticate(db: &PgPool, pepper: &str, key: &str) -> Result<(Actor, Uuid)> {
    let row: AuthRow = sqlx::query_as(
        "SELECT c.id AS credential_id,p.id AS project,p.slug,m.id AS member,pm.role
         FROM api_credentials c
         JOIN project_members pm USING(project_id,member_id)
         JOIN projects p ON p.id=c.project_id JOIN members m ON m.id=c.member_id
         WHERE c.key_hmac=$1 AND m.is_active AND c.revoked_at IS NULL AND (c.expires_at IS NULL
         OR c.expires_at>now())",
    )
    .bind(digest(pepper, key))
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error(401, "UNAUTHORIZED"))?;
    Ok((
        Actor {
            project: row.project,
            slug: row.slug,
            member: row.member,
            role: row.role,
        },
        row.credential_id,
    ))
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
    #[test]
    fn origin_allowlist_parsing() {
        assert!(parse_allowed_origins(None).is_empty());
        let set = parse_allowed_origins(Some(" https://a.example.com , https://b.example.com, "));
        assert_eq!(set.len(), 2);
        assert!(set.contains("https://a.example.com"));
        assert!(set.contains("https://b.example.com"));
    }
    #[test]
    fn rate_limiter_enforces_read_and_write_bursts() {
        let limiter = RateLimiter::new();
        let k1 = Uuid::new_v4();
        let k2 = Uuid::new_v4();
        let t0 = Instant::now();
        for _ in 0..5 {
            assert!(limiter.check_at(k1, true, t0).is_ok());
        }
        let wait = limiter.check_at(k1, true, t0).unwrap_err();
        assert!(wait >= 1);
        // Different key is unaffected
        assert!(limiter.check_at(k2, true, t0).is_ok());
        // Read bucket is separate (burst 20)
        for _ in 0..20 {
            assert!(limiter.check_at(k1, false, t0).is_ok());
        }
        assert!(limiter.check_at(k1, false, t0).is_err());
        // After 3s, 1 write token refills (20/min = 1 per 3s)
        assert!(
            limiter
                .check_at(k1, true, t0 + Duration::from_secs(3))
                .is_ok()
        );
    }
}
