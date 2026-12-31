use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use chrono::{DateTime, Utc};
use service::Project;
use sqlx::{PgConnection, PgPool};

const MAX_OPEN_NOTES_PER_AUTHOR: i64 = 20;

#[derive(Serialize, Deserialize)]
struct NoteCursor {
    project: Uuid,
    epoch: String,
    created_at: DateTime<Utc>,
    id: Uuid,
}

impl NoteCursor {
    fn encode(&self) -> String {
        BASE64.encode(serde_json::to_vec(self).unwrap())
    }
    fn decode(s: &str) -> Result<Self> {
        BASE64
            .decode(s)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| error(400, "INVALID_INPUT"))
    }
}

pub(super) async fn post(
    db: &mut PgConnection,
    a: &Actor,
    x: &PostNote,
    body: &mut Value,
) -> Result<u16> {
    let target = x
        .target_member_id
        .as_deref()
        .map(|s| Uuid::parse_str(s).map_err(|_| error(400, "INVALID_INPUT")))
        .transpose()?;
    if let Some(target_id) = target {
        let valid: Option<i32> = sqlx::query_scalar(
            "SELECT 1 FROM project_members pm
             JOIN members m ON m.id = pm.member_id
             WHERE pm.project_id = $1 AND pm.member_id = $2
               AND pm.role IN ('ADMIN', 'MEMBER') AND m.is_active = TRUE",
        )
        .bind(a.project)
        .bind(target_id)
        .fetch_optional(&mut *db)
        .await?;
        if valid.is_none() {
            return Err(error(404, "MEMBER_NOT_FOUND"));
        }
    }

    let open_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM team_notes
         WHERE project_id = $1 AND author_member_id = $2
           AND acked_at IS NULL AND expires_at > statement_timestamp()",
    )
    .bind(a.project)
    .bind(a.member)
    .fetch_one(&mut *db)
    .await?;
    if open_count >= MAX_OPEN_NOTES_PER_AUTHOR {
        return Err(error(409, "NOTE_LIMIT_EXCEEDED"));
    }

    let ttl = x.ttl_hours.unwrap_or(168);
    let (id, created_at, expires_at): (Uuid, DateTime<Utc>, DateTime<Utc>) = sqlx::query_as(
        "INSERT INTO team_notes(project_id, author_member_id, target_member_id, kind, title, body, created_at, expires_at)
         VALUES($1, $2, $3, $4, $5, $6, statement_timestamp(), statement_timestamp() + make_interval(hours => $7))
         RETURNING id, created_at, expires_at",
    )
    .bind(a.project)
    .bind(a.member)
    .bind(target)
    .bind(&x.kind)
    .bind(&x.title)
    .bind(&x.body)
    .bind(ttl)
    .fetch_one(&mut *db)
    .await?;

    body["note_id"] = json!(id);
    body["kind"] = json!(&x.kind);
    body["title"] = json!(&x.title);
    body["body"] = json!(&x.body);
    body["author_member_id"] = json!(a.member);
    body["target_member_id"] = json!(target);
    body["created_at"] = json!(created_at);
    body["expires_at"] = json!(expires_at);
    Ok(201)
}

type AckRow = (
    Uuid,
    Option<Uuid>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    DateTime<Utc>,
);

pub(super) async fn ack(
    db: &mut PgConnection,
    a: &Actor,
    x: &AckNote,
    body: &mut Value,
) -> Result<u16> {
    let note_id = Uuid::parse_str(&x.note_id).map_err(|_| error(400, "INVALID_INPUT"))?;
    let row: Option<AckRow> = sqlx::query_as(
        "SELECT author_member_id, target_member_id, expires_at, acked_at, statement_timestamp()
             FROM team_notes
             WHERE project_id = $1 AND id = $2
             FOR UPDATE",
    )
    .bind(a.project)
    .bind(note_id)
    .fetch_optional(&mut *db)
    .await?;
    let Some((author, target, expires_at, acked_at, now)) = row else {
        return Err(error(404, "NOTE_NOT_FOUND"));
    };

    // Check authorization before revealing note state (acked/expired).
    let allowed = match target {
        None => author == a.member || a.role == "ADMIN",
        Some(t) => t == a.member || author == a.member || a.role == "ADMIN",
    };
    if !allowed {
        return Err(error(403, "FORBIDDEN_NOT_OWNER"));
    }
    if acked_at.is_some() {
        return Err(error(409, "NOTE_ALREADY_ACKED"));
    }
    if expires_at <= now {
        return Err(error(409, "NOTE_EXPIRED"));
    }

    let acked_ts: DateTime<Utc> = sqlx::query_scalar(
        "UPDATE team_notes
         SET acked_at = statement_timestamp(), acked_by_member_id = $3
         WHERE project_id = $1 AND id = $2
           AND acked_at IS NULL AND expires_at > statement_timestamp()
         RETURNING acked_at",
    )
    .bind(a.project)
    .bind(note_id)
    .bind(a.member)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(|| error(409, "NOTE_EXPIRED"))?;

    body["note_id"] = json!(note_id);
    body["acked_at"] = json!(acked_ts);
    body["acked_by_member_id"] = json!(a.member);
    Ok(200)
}

type NoteRow = (
    Uuid,
    String,
    String,
    String,
    Uuid,
    String,
    Option<Uuid>,
    Option<String>,
    DateTime<Utc>,
    DateTime<Utc>,
    Option<DateTime<Utc>>,
    Option<Uuid>,
);

pub(super) async fn list(
    db: &mut PgConnection,
    a: &Actor,
    p: &Project,
    x: &ListNotes,
    body: &mut Value,
) -> Result<()> {
    let limit = x.limit.unwrap_or(20);
    require((1..=50).contains(&limit))?;
    let include_acked = x.include_acked.unwrap_or(false);
    let include_sent = x.include_sent.unwrap_or(false);
    let cursor = x.cursor.as_deref().map(NoteCursor::decode).transpose()?;
    if let Some(ref c) = cursor {
        require(c.project == a.project && c.epoch == p.server_epoch)?;
    }

    let now: DateTime<Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&mut *db)
        .await?;
    let (has_cursor, cur_at, cur_id) = match &cursor {
        Some(c) => (true, c.created_at, c.id),
        None => (false, now, Uuid::nil()),
    };

    let rows: Vec<NoteRow> = sqlx::query_as(
        "SELECT n.id, n.kind, n.title, n.body,
                n.author_member_id, am.display_name,
                n.target_member_id, tm.display_name,
                n.created_at, n.expires_at, n.acked_at, n.acked_by_member_id
         FROM team_notes n
         JOIN members am ON am.id = n.author_member_id
         LEFT JOIN members tm ON tm.id = n.target_member_id
         WHERE n.project_id = $1
           AND (n.target_member_id IS NULL OR n.target_member_id = $2 OR ($3 AND n.author_member_id = $2))
           AND ($4 OR (n.acked_at IS NULL AND n.expires_at > $5))
           AND (NOT $6 OR (n.created_at, n.id) < ($7, $8))
         ORDER BY n.created_at DESC, n.id DESC
         LIMIT $9",
    )
    .bind(a.project)
    .bind(a.member)
    .bind(include_sent)
    .bind(include_acked)
    .bind(now)
    .bind(has_cursor)
    .bind(cur_at)
    .bind(cur_id)
    .bind((limit + 1) as i64)
    .fetch_all(&mut *db)
    .await?;

    let has_more = rows.len() > limit;
    let take = rows.len().min(limit);
    let mut notes = Vec::with_capacity(take);
    let mut next_cursor: Option<String> = None;
    for (i, r) in rows.into_iter().take(take).enumerate() {
        if has_more && i + 1 == take {
            next_cursor = Some(
                NoteCursor {
                    project: a.project,
                    epoch: p.server_epoch.clone(),
                    created_at: r.8,
                    id: r.0,
                }
                .encode(),
            );
        }
        notes.push(json!({
            "note_id": r.0,
            "kind": r.1,
            "title": r.2,
            "body": r.3,
            "author_member_id": r.4,
            "author_name": r.5,
            "target_member_id": r.6,
            "target_name": r.7,
            "created_at": r.8,
            "expires_at": r.9,
            "acked_at": r.10,
            "acked_by_member_id": r.11,
        }));
    }
    let count = notes.len();
    body["notes"] = Value::Array(notes);
    body["count"] = json!(count);
    body["has_more"] = json!(has_more);
    body["next_cursor"] = json!(next_cursor);
    Ok(())
}

pub(super) async fn count_open(
    db: &mut PgConnection,
    a: &Actor,
    now: DateTime<Utc>,
) -> Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM team_notes
         WHERE project_id = $1
           AND acked_at IS NULL
           AND expires_at > $3
           AND (target_member_id IS NULL OR target_member_id = $2)",
    )
    .bind(a.project)
    .bind(a.member)
    .bind(now)
    .fetch_one(&mut *db)
    .await?;
    Ok(n)
}

pub async fn cleanup_expired_notes(db: &PgPool, retention_days: i32) -> Result<u64> {
    let days = retention_days.clamp(1, 365);
    let res = sqlx::query(
        "DELETE FROM team_notes
         WHERE expires_at < NOW() - make_interval(days => $1)
            OR acked_at < NOW() - make_interval(days => $1)",
    )
    .bind(days)
    .execute(db)
    .await?;
    Ok(res.rows_affected())
}
