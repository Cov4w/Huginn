pub mod integrity;
pub mod snapshot;
pub mod uploader;

use chrono::Utc;
use sqlx::PgPool;
use std::{path::Path, time::Duration};
pub use uploader::{BackupBackend, RcloneConfig};
use uuid::Uuid;

pub struct BackupConfig {
    pub database_url: String,
    pub backend: BackupBackend,
    pub pg_dump_bin: String,
    pub tmp_root: std::path::PathBuf,
    pub retry_base: Duration,
    pub max_attempts: u32,
    pub alert_webhook_url: Option<String>,
}

pub async fn run_backup_cycle(db: &PgPool, cfg: &BackupConfig) -> Result<String, String> {
    let (_tx, rx) = tokio::sync::watch::channel(false);
    run_backup_cycle_cancellable(db, cfg, rx).await
}

pub async fn run_backup_cycle_cancellable(
    db: &PgPool,
    cfg: &BackupConfig,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
) -> Result<String, String> {
    let started_at = Utc::now();
    let backup_id = format!(
        "{}-{}",
        started_at.format("%Y-%m-%dT%H-%M-%SZ"),
        &Uuid::new_v4().simple().to_string()[..8]
    );
    let storage_uri = cfg.backend.storage_uri(&backup_id);
    sqlx::query(
        "INSERT INTO backup_history(backup_id, started_at, status, storage_uri)
         VALUES($1, $2, 'RUNNING', $3)",
    )
    .bind(&backup_id)
    .bind(started_at)
    .bind(&storage_uri)
    .execute(db)
    .await
    .map_err(|e| format!("insert backup_history: {e}"))?;

    let work_dir = cfg.tmp_root.join(format!("huginn-backup-{backup_id}"));
    let result = tokio::select! {
        r = execute_backup_inner(db, cfg, &backup_id, started_at, &work_dir) => r,
        _ = shutdown_rx.changed() => Err("backup cancelled on shutdown".to_owned()),
    };
    if work_dir.exists()
        && let Err(e) = std::fs::remove_dir_all(&work_dir)
    {
        eprintln!(
            r#"{{"level":"WARN","event":"cleanup_tmp_failed","backup_id":"{backup_id}","error":{:?}}}"#,
            e.to_string()
        );
    }

    match result {
        Ok((ctx_versions, total_bytes, manifest_sha)) => {
            sqlx::query(
                "UPDATE backup_history
                 SET completed_at=$2, status='SUCCESS', context_versions=$3, size_bytes=$4, sha256=$5
                 WHERE backup_id=$1",
            )
            .bind(&backup_id)
            .bind(Utc::now())
            .bind(&ctx_versions)
            .bind(total_bytes as i64)
            .bind(&manifest_sha)
            .execute(db)
            .await
            .map_err(|e| format!("update backup_history(SUCCESS): {e}"))?;
            Ok(backup_id)
        }
        Err(err) => {
            let sanitized = sanitize_error(&err);
            if let Err(e) = sqlx::query(
                "UPDATE backup_history
                 SET completed_at=$2, status='FAILED', error_message=$3
                 WHERE backup_id=$1",
            )
            .bind(&backup_id)
            .bind(Utc::now())
            .bind(&sanitized)
            .execute(db)
            .await
            {
                eprintln!(
                    r#"{{"level":"ERROR","event":"history_update_failed","backup_id":"{backup_id}","error":{:?}}}"#,
                    e.to_string()
                );
            }
            if let Some(url) = cfg.alert_webhook_url.as_deref() {
                uploader::send_failure_alert(url, &backup_id, &sanitized).await;
            }
            Err(sanitized)
        }
    }
}

async fn execute_backup_inner(
    db: &PgPool,
    cfg: &BackupConfig,
    backup_id: &str,
    started_at: chrono::DateTime<Utc>,
    work_dir: &Path,
) -> Result<(serde_json::Value, u64, String), String> {
    std::fs::create_dir_all(work_dir).map_err(|e| format!("create work_dir: {e}"))?;
    let snap =
        snapshot::capture_consistent_snapshot(db, &cfg.database_url, work_dir, &cfg.pg_dump_bin)
            .await?;
    let completed_at = Utc::now();
    let (_manifest, manifest_sha, total_bytes) = integrity::write_manifest_and_checksums(
        work_dir,
        integrity::ManifestInput {
            backup_id,
            started_at,
            completed_at,
            database_version: &snap.database_version,
            server_epochs: snap.server_epochs,
            context_versions: snap.context_versions.clone(),
            relative_paths: &snap.relative_files,
        },
    )
    .map_err(|e| format!("write manifest/checksums: {e}"))?;

    let up =
        uploader::Uploader::from_backend(cfg.backend.clone(), cfg.retry_base, cfg.max_attempts)?;
    // 1. Upload immutable backup bundle artifacts first
    for rel in &snap.relative_files {
        let ct = if rel.ends_with(".json") {
            "application/json"
        } else {
            "application/octet-stream"
        };
        up.put_file(
            &format!("backups/{backup_id}/{rel}"),
            &work_dir.join(rel),
            ct,
        )
        .await?;
    }
    up.put_file(
        &format!("backups/{backup_id}/manifest.json"),
        &work_dir.join("manifest.json"),
        "application/json",
    )
    .await?;
    up.put_file(
        &format!("backups/{backup_id}/checksum.sha256"),
        &work_dir.join("checksum.sha256"),
        "text/plain",
    )
    .await?;

    // 2. Only after the immutable bundle is fully verified, update per-project latest pointers
    for project_id in &snap.project_ids {
        let rel = format!("projects/{project_id}/context.json");
        up.put_file(
            &format!("projects/{project_id}/latest/context.json"),
            &work_dir.join(&rel),
            "application/json",
        )
        .await?;
        up.put_file(
            &format!("projects/{project_id}/latest/manifest.json"),
            &work_dir.join("manifest.json"),
            "application/json",
        )
        .await
        .map_err(|e| format!("partial latest update for project {project_id}: {e}"))?;
    }

    Ok((snap.context_versions, total_bytes, manifest_sha))
}

fn sanitize_error(msg: &str) -> String {
    let trimmed: String = msg.chars().take(500).collect();
    if trimmed.contains("postgres://")
        || trimmed.contains("postgresql://")
        || trimmed.contains("PGPASSWORD")
    {
        "backup failed (database error details redacted)".into()
    } else {
        trimmed
    }
}

#[cfg(test)]
mod tests;
