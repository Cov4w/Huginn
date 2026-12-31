use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as BASE64};
use chrono::{DateTime, Utc};
use service::Project;
use sqlx::PgConnection;

#[derive(Serialize, Deserialize)]
struct Cursor {
    project: Uuid,
    epoch: String,
    version: i64,
    at: DateTime<Utc>,
    active: bool,
    updated: DateTime<Utc>,
    id: Uuid,
}
impl Cursor {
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
const BUDGET: usize = 32 * 1024;
fn compact(task: &mut Value) {
    if let Some(files) = task["changed_files"].as_array_mut() {
        let total = files.len();
        files.truncate(50);
        if total > 50 {
            task["changed_files_total"] = json!(total)
        }
    }
}
fn fits(body: &Value) -> bool {
    serde_json::to_vec(body).unwrap().len() <= BUDGET
}

pub async fn page(
    db: &mut PgConnection,
    a: &Actor,
    p: &Project,
    s3: Option<&s3::S3Config>,
    cmd: Command,
    body: &mut Value,
) -> Result<()> {
    let (q, limit) = match cmd {
        Command::Context(x) => (x, None),
        Command::List(x) => (
            Context {
                project_id: None,
                scope_prefix: None,
                member_id: x.member_id,
                status: x.status,
                include_completed: None,
                since_hours: None,
                completed_limit: None,
                as_of_context_version: x.as_of_context_version,
                cursor: x.cursor,
            },
            Some(x.limit.unwrap_or(50)),
        ),
        _ => unreachable!(),
    };
    let context = limit.is_none();
    let hours = q.since_hours.unwrap_or(24);
    let completed = q.completed_limit.unwrap_or(10);
    require(
        (1..=168).contains(&hours) && completed <= 50 && (1..=100).contains(&limit.unwrap_or(50)),
    )?;
    require(matches!(
        q.status.as_deref(),
        None | Some("IN_PROGRESS" | "STALE" | "PAUSED" | "COMPLETED" | "CANCELLED")
    ))?;
    let member = q
        .member_id
        .map(|m| Uuid::parse_str(&m).map_err(|_| error(400, "INVALID_INPUT")))
        .transpose()?;
    let prefix = q.scope_prefix.map(|s| path(&s, true)).transpose()?;
    let cursor = q.cursor.as_deref().map(Cursor::decode).transpose()?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&mut *db)
        .await?;
    let version = q
        .as_of_context_version
        .or(cursor.as_ref().map(|c| c.version))
        .unwrap_or(p.context_version);
    require(version >= 0 && version <= p.context_version && q.as_of_context_version != Some(0))?;
    let pos = cursor.unwrap_or(Cursor {
        project: a.project,
        epoch: p.server_epoch.clone(),
        version,
        at: now,
        active: true,
        updated: now,
        id: Uuid::nil(),
    });
    require(
        pos.version == version
            && pos.project == a.project
            && pos.epoch == p.server_epoch
            && pos.at <= now,
    )?;
    let cutoff = pos
        .at
        .checked_sub_signed(chrono::Duration::hours(hours.into()))
        .ok_or_else(|| error(400, "INVALID_INPUT"))?;
    // Freeze the latest event per task before filtering or applying the keyset.
    let rows = sqlx::query_as::<_, Row>(
        "WITH history AS (
         SELECT DISTINCT ON (task_id) task_id,payload->'task' AS t FROM task_events
         WHERE NOT $13 AND project_id=$1 AND context_version<=$2 AND payload ? 'task'
         ORDER BY task_id,context_version DESC,id DESC
         ), snapshot AS (
         SELECT task_id,t FROM history
         UNION ALL SELECT id,task FROM task_snapshot WHERE $13 AND project_id=$1
         ), filtered AS (
         SELECT task_id,t,($3 AND t->>'status' IN ('IN_PROGRESS','STALE','PAUSED')) AS active,
         (t->>'updated_at')::timestamptz AS updated
         FROM snapshot WHERE ($4::text IS NULL OR t->>'status'=$4)
         AND ($5::uuid IS NULL OR (t->>'member_id')::uuid=$5)
         AND ($6::text IS NULL OR EXISTS (SELECT 1 FROM jsonb_array_elements(t->'scope') s
         WHERE s->>'path'=$6 OR (s->>'type'='PATH' AND ($6='.' OR s->>'path'='.' OR
         starts_with(s->>'path',$6||'/') OR starts_with($6,(s->>'path')||'/')))))
         AND (NOT $3 OR t->>'status' IN ('IN_PROGRESS','STALE','PAUSED')
         OR ($7 AND t->>'status'='COMPLETED' AND (t->>'completed_at')::timestamptz >= $8))
         ), counted AS (SELECT *,count(*) FILTER (WHERE active) OVER () AS total FROM filtered)
         SELECT task_id,t,active,updated,total FROM counted
         WHERE $9 OR (active,updated,task_id)<($10,$11,$12)
         ORDER BY active DESC,updated DESC,task_id DESC LIMIT 101",
    )
    .bind(a.project)
    .bind(version)
    .bind(context)
    .bind(q.status)
    .bind(member)
    .bind(prefix)
    .bind(q.include_completed.unwrap_or(true) && completed > 0)
    .bind(cutoff)
    .bind(q.cursor.is_none())
    .bind(pos.active)
    .bind(pos.updated)
    .bind(pos.id)
    .bind(version == p.context_version)
    .fetch_all(&mut *db)
    .await?;
    body["context_version"] = json!(version);
    body["pagination"] =
        json!({"as_of_context_version":version,"truncated":false,"next_cursor":null});
    if context {
        body["pagination"]["active_total"] = json!(rows.first().map_or(0, |r| r.4));
        body["pagination"]["completed_returned"] = json!(0);
        body["active_tasks"] = json!([]);
        body["completed_tasks"] = json!([]);
        body["read_only"] = json!(p.recovery_state != "NORMAL" || a.role == "READONLY");
        body["recovery_state"] = json!(p.recovery_state);
        body["generated_at"] = json!(now);
        body["data_source"] = json!("LIVE_SERVER");
        body["fallback"] = s3
            .and_then(|cfg| s3::presign_get_url(cfg, &s3::latest_context_key(a.project), now).ok())
            .map(|(url, expires_at)| {
                json!({
                    "context_presigned_url": url,
                    "expires_at": expires_at.to_rfc3339()
                })
            })
            .unwrap_or(Value::Null);
        body["backup_age_minutes"] = Value::Null;
        if q.cursor.is_none() && q.as_of_context_version.is_none() {
            body["open_notes_count"] = json!(notes::count_open(db, a, now).await?);
        }
    } else {
        body["tasks"] = json!([])
    }
    fill(body, rows, pos, limit, completed)
}

type Row = (Uuid, Value, bool, DateTime<Utc>, i64);
fn fill(
    body: &mut Value,
    rows: Vec<Row>,
    mut pos: Cursor,
    limit: Option<usize>,
    completed: usize,
) -> Result<()> {
    let context = limit.is_none();
    let n = rows.len();
    for (i, (id, mut task, active, updated, _)) in rows.into_iter().enumerate() {
        let (field, cap) = if let Some(l) = limit {
            ("tasks", l)
        } else if active {
            ("active_tasks", 50)
        } else {
            ("completed_tasks", completed)
        };
        let count = body[field].as_array().unwrap().len();
        if count == cap {
            break;
        }
        if context {
            compact(&mut task)
        }
        let old = body["pagination"].clone();
        pos.active = active;
        pos.updated = updated;
        pos.id = id;
        let more = i + 1 < n;
        body["pagination"]["truncated"] = json!(more);
        body["pagination"]["next_cursor"] = if more {
            json!(pos.encode())
        } else {
            Value::Null
        };
        if context && !active {
            body["pagination"]["completed_returned"] = json!(count + 1)
        }
        body[field].as_array_mut().unwrap().push(task);
        if context && !fits(body) {
            if i == 0 {
                let task = &mut body[field][0];
                if task["changed_files_total"].is_null() {
                    task["changed_files_total"] =
                        json!(task["changed_files"].as_array().map_or(0, Vec::len))
                }
                while !fits(body) {
                    if body[field][0]["changed_files"]
                        .as_array_mut()
                        .and_then(Vec::pop)
                        .is_none()
                    {
                        return Err(error(500, "CONTEXT_ITEM_TOO_LARGE"));
                    }
                }
            } else {
                body[field].as_array_mut().unwrap().pop();
                body["pagination"] = old;
                break;
            }
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn cursor() -> Cursor {
        Cursor {
            project: Uuid::new_v4(),
            epoch: "epoch".into(),
            version: 42,
            at: Utc::now(),
            active: true,
            updated: Utc::now(),
            id: Uuid::nil(),
        }
    }
    #[test]
    fn active_first_and_resume() {
        for size in [10, 2000] {
            let mut body = json!({"active_tasks":[],"completed_tasks":[],"pagination":{}});
            let rows = (0..52)
                .map(|i| {
                    (
                        Uuid::new_v4(),
                        json!({"title":"a".repeat(size)}),
                        i < 51,
                        Utc::now(),
                        51,
                    )
                })
                .collect();
            fill(&mut body, rows, cursor(), None, 10).unwrap();
            assert!(fits(&body));
            let n = body["active_tasks"].as_array().unwrap().len();
            if size == 10 {
                assert_eq!(n, 50)
            } else {
                assert!((1..50).contains(&n))
            }
            assert_eq!(body["completed_tasks"], json!([]));
            assert_eq!(body["pagination"]["truncated"], true);
            let next = Cursor::decode(body["pagination"]["next_cursor"].as_str().unwrap()).unwrap();
            assert_eq!(next.version, 42);
            assert!(!next.id.is_nil());
        }
    }
    #[test]
    fn budget() {
        let mut x = json!({"changed_files":vec!["한".repeat(256);100]});
        assert!(!fits(&x));
        compact(&mut x);
        assert_eq!(x["changed_files_total"], 100);
        assert_eq!(x["changed_files"].as_array().unwrap().len(), 50);
        assert!(!fits(&x));
        let mut body = json!({"completed_tasks":[],"pagination":{}});
        fill(
            &mut body,
            vec![(Uuid::new_v4(), x, false, Utc::now(), 0)],
            cursor(),
            None,
            10,
        )
        .unwrap();
        assert!(fits(&body));
        assert_eq!(body["completed_tasks"][0]["changed_files_total"], 100);
        assert!(Cursor::decode("bogus").is_err());
    }
}
