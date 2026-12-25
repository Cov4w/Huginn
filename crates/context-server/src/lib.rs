use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use sqlx::PgPool;
use tcrs_core::{Actor, Result, clean, error};
use uuid::Uuid;

pub static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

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
}
