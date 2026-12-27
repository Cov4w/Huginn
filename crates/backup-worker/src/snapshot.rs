use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use sqlx::{Connection, PgPool};
use std::path::Path;
use tcrs_core::TRUST;
use tokio::process::Command;
use url::Url;
use uuid::Uuid;

pub struct SnapshotResult {
    pub database_version: String,
    pub server_epochs: Value,
    pub context_versions: Value,
    pub project_ids: Vec<Uuid>,
    pub relative_files: Vec<String>,
}

fn percent_decode(raw: &str) -> Result<String, String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err("invalid percent-encoding in DATABASE_URL".into());
            }
            let hex_pair = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| "invalid utf8 in DATABASE_URL".to_owned())?;
            let val = u8::from_str_radix(hex_pair, 16)
                .map_err(|_| "invalid hex in DATABASE_URL".to_owned())?;
            out.push(val);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid utf8 in DATABASE_URL".to_owned())
}

fn pg_env_from_url(database_url: &str) -> Result<Vec<(&'static str, String)>, String> {
    let parsed = Url::parse(database_url).map_err(|_| "invalid DATABASE_URL".to_owned())?;
    let mut envs = Vec::new();
    if let Some(host) = parsed.host_str() {
        envs.push(("PGHOST", host.to_owned()));
    }
    if let Some(port) = parsed.port() {
        envs.push(("PGPORT", port.to_string()));
    }
    if !parsed.username().is_empty() {
        envs.push(("PGUSER", percent_decode(parsed.username())?));
    }
    if let Some(pw) = parsed.password() {
        envs.push(("PGPASSWORD", percent_decode(pw)?));
    }
    let db_name = parsed.path().trim_start_matches('/');
    if !db_name.is_empty() {
        envs.push(("PGDATABASE", percent_decode(db_name)?));
    }
    for (k, v) in parsed.query_pairs() {
        if k == "sslmode" && !v.is_empty() {
            envs.push(("PGSSLMODE", v.into_owned()));
        }
    }
    Ok(envs)
}

/// Captures a logically consistent PostgreSQL dump (`pg_dump --snapshot`) and per-project
/// fallback `context.json` snapshots from the exact same REPEATABLE READ READ ONLY transaction.
pub async fn capture_consistent_snapshot(
    db: &PgPool,
    database_url: &str,
    dir: &Path,
    pg_dump_bin: &str,
) -> Result<SnapshotResult, String> {
    let pg_envs = pg_env_from_url(database_url)?;
    let mut conn = db
        .acquire()
        .await
        .map_err(|e| format!("acquire db connection: {e}"))?;
    let mut tx = conn
        .begin()
        .await
        .map_err(|e| format!("begin snapshot tx: {e}"))?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("set isolation: {e}"))?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await
        .map_err(|e| format!("set utc: {e}"))?;

    let snapshot_id: String = sqlx::query_scalar("SELECT pg_export_snapshot()")
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| format!("export snapshot: {e}"))?;
    let database_version: String = sqlx::query_scalar("SHOW server_version")
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| format!("show server_version: {e}"))?;
    let now: DateTime<Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| format!("timestamp: {e}"))?;

    type ProjectRow = (Uuid, String, i64, String, String);
    let projects: Vec<ProjectRow> = sqlx::query_as(
        "SELECT id, slug, context_version, server_epoch, recovery_state
         FROM projects
         ORDER BY id",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| format!("query projects: {e}"))?;

    let mut versions = Map::new();
    let mut epochs = Map::new();
    let mut project_ids = Vec::with_capacity(projects.len());
    let mut relative_files = Vec::with_capacity(projects.len() + 1);

    for (project_id, slug, ctx_ver, server_epoch, recovery_state) in projects {
        versions.insert(project_id.to_string(), json!(ctx_ver));
        epochs.insert(project_id.to_string(), json!(&server_epoch));
        project_ids.push(project_id);

        let active_total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tasks
             WHERE project_id = $1 AND status IN ('IN_PROGRESS', 'PAUSED', 'STALE')",
        )
        .bind(project_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| format!("count active tasks: {e}"))?;

        let mut active_tasks: Vec<Value> = sqlx::query_scalar(
            "SELECT task FROM task_snapshot
             WHERE project_id = $1
               AND task->>'status' IN ('IN_PROGRESS', 'PAUSED', 'STALE')
             ORDER BY (task->>'updated_at')::timestamptz DESC, id DESC
             LIMIT 201",
        )
        .bind(project_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| format!("query active tasks: {e}"))?;

        let mut completed_tasks: Vec<Value> = sqlx::query_scalar(
            "SELECT task FROM task_snapshot
             WHERE project_id = $1
               AND task->>'status' = 'COMPLETED'
               AND (task->>'completed_at')::timestamptz >= $2 - INTERVAL '24 hours'
             ORDER BY (task->>'updated_at')::timestamptz DESC, id DESC
             LIMIT 51",
        )
        .bind(project_id)
        .bind(now)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| format!("query completed tasks: {e}"))?;

        let active_truncated = active_tasks.len() > 200;
        if active_truncated {
            active_tasks.truncate(200);
        }
        let completed_truncated = completed_tasks.len() > 50;
        if completed_truncated {
            completed_tasks.truncate(50);
        }
        let truncated = active_truncated || completed_truncated;
        let completed_returned = completed_tasks.len();

        let snapshot_json = json!({
            "schema_version": "1.0",
            "server_epoch": server_epoch,
            "context_version": ctx_ver,
            "project_id": project_id,
            "project_slug": slug,
            "recovery_state": recovery_state,
            "read_only": true,
            "data_source": "CLOUD_BACKUP_FALLBACK",
            "generated_at": now.to_rfc3339(),
            "backup_age_minutes": Value::Null,
            "_trust_boundary": TRUST,
            "fallback": Value::Null,
            "pagination": {
                "as_of_context_version": ctx_ver,
                "active_total": active_total,
                "completed_returned": completed_returned,
                "truncated": truncated,
                "next_cursor": Value::Null
            },
            "active_tasks": active_tasks,
            "completed_tasks": completed_tasks
        });
        let rel = format!("projects/{project_id}/context.json");
        let full = dir.join(&rel);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
        }
        let bytes =
            serde_json::to_vec_pretty(&snapshot_json).map_err(|e| format!("serialize: {e}"))?;
        std::fs::write(&full, bytes).map_err(|e| format!("write context.json: {e}"))?;
        relative_files.push(rel);
    }

    // Hold the REPEATABLE READ transaction open while pg_dump imports the exact same snapshot.
    // Pass credentials via PG* env vars (never as CLI argument in /proc/pid/cmdline).
    let dump_path = dir.join("database.dump");
    let mut cmd = Command::new(pg_dump_bin);
    cmd.kill_on_drop(true)
        .arg("--format=custom")
        .arg("--compress=6")
        .arg(format!("--snapshot={snapshot_id}"))
        .arg("--exclude-table-data=api_credentials")
        .arg("--exclude-table-data=idempotency_keys")
        .arg("--exclude-table-data=oauth_auth_requests")
        .arg("--file")
        .arg(&dump_path);
    for (k, v) in pg_envs {
        cmd.env(k, v);
    }
    let output = cmd
        .output()
        .await
        .map_err(|e| format!("spawn pg_dump: {e}"))?;

    let commit_res = tx.commit().await;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "pg_dump failed ({}): {}",
            output.status,
            stderr.trim()
        ));
    }
    commit_res.map_err(|e| format!("commit snapshot tx: {e}"))?;
    relative_files.push("database.dump".into());

    Ok(SnapshotResult {
        database_version,
        server_epochs: Value::Object(epochs),
        context_versions: Value::Object(versions),
        project_ids,
        relative_files,
    })
}
