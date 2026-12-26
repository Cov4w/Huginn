use super::*;
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    routing::{post, put},
};
use sha2::Digest;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tcrs_core::s3::S3Config;

#[test]
fn manifest_and_checksums_are_valid_and_deterministic() {
    let dir = std::env::temp_dir().join(format!("huginn-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("projects/p1")).unwrap();
    std::fs::write(dir.join("database.dump"), b"dummy-pg-dump-bytes").unwrap();
    std::fs::write(dir.join("projects/p1/context.json"), br#"{"ok":true}"#).unwrap();

    let now = Utc::now();
    let paths = vec!["database.dump".into(), "projects/p1/context.json".into()];
    let (manifest, sha, total) = integrity::write_manifest_and_checksums(
        &dir,
        integrity::ManifestInput {
            backup_id: "2026-12-25T03-00-00Z-abcd1234",
            started_at: now,
            completed_at: now,
            database_version: "17.2",
            server_epochs: serde_json::json!({"p1": "ep_1"}),
            context_versions: serde_json::json!({"p1": 42}),
            relative_paths: &paths,
        },
    )
    .unwrap();
    assert_eq!(manifest.status, "SUCCESS");
    assert_eq!(manifest.server_epochs["p1"], "ep_1");
    assert_eq!(manifest.files.len(), 2);
    assert_eq!(sha.len(), 64);
    assert!(total > 0);

    let checksum_text = std::fs::read_to_string(dir.join("checksum.sha256")).unwrap();
    assert!(checksum_text.contains("  database.dump"));
    assert!(checksum_text.contains("  manifest.json"));
    assert!(checksum_text.contains("  projects/p1/context.json"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn uploader_streams_retries_and_verifies_head_tc019() {
    type MockState = (
        Arc<AtomicUsize>,
        Arc<Mutex<HashMap<String, (usize, String)>>>,
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let stored = Arc::new(Mutex::new(HashMap::<String, (usize, String)>::new()));

    let app = Router::new()
        .route(
            "/{*key}",
            put(
                |State((attempts, stored)): State<MockState>,
                 axum::extract::Path(key): axum::extract::Path<String>,
                 body: Bytes| async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst);
                    if n < 2 {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        let sha = sha2::Sha256::digest(&body);
                        let b64 =
                            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, sha);
                        stored.lock().unwrap().insert(key, (body.len(), b64));
                        StatusCode::OK
                    }
                },
            )
            .head(
                |State((_, stored)): State<MockState>,
                 axum::extract::Path(key): axum::extract::Path<String>| async move {
                    if let Some((len, b64)) = stored.lock().unwrap().get(&key).cloned() {
                        (
                            StatusCode::OK,
                            [
                                ("content-length", len.to_string()),
                                ("x-amz-checksum-sha256", b64),
                            ],
                        )
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            [
                                ("content-length", "0".into()),
                                ("x-amz-checksum-sha256", String::new()),
                            ],
                        )
                    }
                },
            ),
        )
        .with_state((attempts.clone(), stored.clone()));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let tmp = std::env::temp_dir().join(format!("huginn-up-{}", Uuid::new_v4()));
    std::fs::write(&tmp, b"hello-backup-stream").unwrap();

    let s3 = S3Config::new(
        format!("http://{addr}"),
        "test-bucket".into(),
        "auto".into(),
        "AKIA".into(),
        "SECRET".into(),
        3600,
    )
    .unwrap();
    let up = uploader::Uploader::new(s3, Duration::from_millis(10), 3).unwrap();
    // 1. Valid Base64 x-amz-checksum-sha256 passes HEAD verification
    up.put_file("backups/b1/manifest.json", &tmp, "application/json")
        .await
        .unwrap();
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        stored
            .lock()
            .unwrap()
            .get("test-bucket/backups/b1/manifest.json")
            .map(|(l, _)| *l),
        Some(19)
    );

    // 2. Tampered Base64 x-amz-checksum-sha256 MUST fail HEAD verification
    let bad_app = Router::new().route(
        "/{*key}",
        put(|| async { StatusCode::OK }).head(|| async {
            let wrong =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0u8; 32]);
            (
                StatusCode::OK,
                [
                    ("content-length", "19".to_owned()),
                    ("x-amz-checksum-sha256", wrong),
                ],
            )
        }),
    );
    let bad_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bad_addr = bad_listener.local_addr().unwrap();
    let bad_srv = tokio::spawn(async move {
        let _ = axum::serve(bad_listener, bad_app).await;
    });
    let bad_s3 = S3Config::new(
        format!("http://{bad_addr}"),
        "test-bucket".into(),
        "auto".into(),
        "AKIA".into(),
        "SECRET".into(),
        3600,
    )
    .unwrap();
    let bad_up = uploader::Uploader::new(bad_s3, Duration::from_millis(10), 1).unwrap();
    let bad_err = bad_up
        .put_file("backups/b1/tampered", &tmp, "application/octet-stream")
        .await
        .unwrap_err();
    assert!(bad_err.contains("HEAD checksum mismatch"), "{bad_err}");

    // 2b. Missing x-amz-checksum-sha256 on HEAD MUST also fail verification
    let miss_app = Router::new().route(
        "/{*key}",
        put(|| async { StatusCode::OK })
            .head(|| async { (StatusCode::OK, [("content-length", "19".to_owned())]) }),
    );
    let miss_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let miss_addr = miss_listener.local_addr().unwrap();
    let miss_srv = tokio::spawn(async move {
        let _ = axum::serve(miss_listener, miss_app).await;
    });
    let miss_s3 = S3Config::new(
        format!("http://{miss_addr}"),
        "test-bucket".into(),
        "auto".into(),
        "AKIA".into(),
        "SECRET".into(),
        3600,
    )
    .unwrap();
    let miss_up = uploader::Uploader::new(miss_s3, Duration::from_millis(10), 1).unwrap();
    let miss_err = miss_up
        .put_file("backups/b1/missing", &tmp, "application/octet-stream")
        .await
        .unwrap_err();
    assert!(
        miss_err.contains("HEAD response missing x-amz-checksum-sha256"),
        "{miss_err}"
    );
    miss_srv.abort();

    // 3. Exhausted retries on 500 return error
    let fail_app = Router::new().route(
        "/{*key}",
        put(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
    );
    let fail_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fail_addr = fail_listener.local_addr().unwrap();
    let fail_srv = tokio::spawn(async move {
        let _ = axum::serve(fail_listener, fail_app).await;
    });
    let fail_s3 = S3Config::new(
        format!("http://{fail_addr}"),
        "test-bucket".into(),
        "auto".into(),
        "AKIA".into(),
        "SECRET".into(),
        3600,
    )
    .unwrap();
    let fail_up = uploader::Uploader::new(fail_s3, Duration::from_millis(10), 3).unwrap();
    let err = fail_up
        .put_file("backups/b1/x", &tmp, "application/octet-stream")
        .await
        .unwrap_err();
    assert!(err.contains("3 attempts"));

    let _ = std::fs::remove_file(&tmp);
    srv.abort();
    bad_srv.abort();
    fail_srv.abort();
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL 17 database via DATABASE_URL and matching pg_dump"]
async fn postgres_consistent_snapshot_and_failure_history_tc007_tc019() {
    let url = std::env::var("DATABASE_URL").unwrap();
    let db = PgPool::connect(&url).await.unwrap();
    sqlx::migrate!("../../migrations").run(&db).await.unwrap();

    // Create project + member + api_credential + idempotency_key to prove sensitive tables are excluded
    let slug = format!("bak-{}", Uuid::new_v4());
    let project_id: Uuid = sqlx::query_scalar(
        "INSERT INTO projects(slug, name, server_epoch) VALUES($1, $1, 'ep_bak') RETURNING id",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    let member_id: Uuid = sqlx::query_scalar(
        "INSERT INTO members(external_key, display_name) VALUES($1, 'BakUser') RETURNING id",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO project_members(project_id, member_id, role) VALUES($1, $2, 'ADMIN')")
        .bind(project_id)
        .bind(member_id)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO api_credentials(project_id, member_id, label, key_prefix, key_hmac)
         VALUES($1, $2, 'bak-test', 'deadbeef', $3)",
    )
    .bind(project_id)
    .bind(member_id)
    .bind(sha2::Sha256::digest(slug.as_bytes()).to_vec())
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO idempotency_keys(project_id, member_id, key, request_hash, response_status, response_body)
         VALUES($1, $2, 'bak-idem-01', $3, 200, '{}'::jsonb)",
    )
    .bind(project_id)
    .bind(member_id)
    .bind(sha2::Sha256::digest(b"req").to_vec())
    .execute(&db)
    .await
    .unwrap();

    // Start local mock S3 server capturing upload order, sizes, and injectable failure toggle
    type S3Mock = (
        Arc<Mutex<Vec<String>>>,
        Arc<Mutex<HashMap<String, Vec<u8>>>>,
        Arc<AtomicBool>,
    );
    let uploaded_order = Arc::new(Mutex::new(Vec::<String>::new()));
    let stored = Arc::new(Mutex::new(HashMap::<String, Vec<u8>>::new()));
    let fail_mode = Arc::new(AtomicBool::new(false));
    let app = Router::new()
        .route(
            "/{*key}",
            put(
                |State((order, store, fail)): State<S3Mock>,
                 axum::extract::Path(key): axum::extract::Path<String>,
                 body: Bytes| async move {
                    if fail.load(Ordering::SeqCst) {
                        return StatusCode::INTERNAL_SERVER_ERROR;
                    }
                    order.lock().unwrap().push(key.clone());
                    store.lock().unwrap().insert(key, body.to_vec());
                    StatusCode::OK
                },
            )
            .head(
                |State((_, store, fail)): State<S3Mock>,
                 axum::extract::Path(key): axum::extract::Path<String>| async move {
                    if fail.load(Ordering::SeqCst) {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            [
                                ("content-length", "0".into()),
                                ("x-amz-checksum-sha256", String::new()),
                            ],
                        );
                    }
                    if let Some(b) = store.lock().unwrap().get(&key) {
                        let sha = sha2::Sha256::digest(b);
                        let b64 =
                            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, sha);
                        (
                            StatusCode::OK,
                            [
                                ("content-length", b.len().to_string()),
                                ("x-amz-checksum-sha256", b64),
                            ],
                        )
                    } else {
                        (
                            StatusCode::NOT_FOUND,
                            [
                                ("content-length", "0".into()),
                                ("x-amz-checksum-sha256", String::new()),
                            ],
                        )
                    }
                },
            ),
        )
        .with_state((uploaded_order.clone(), stored.clone(), fail_mode.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let alerts = Arc::new(AtomicUsize::new(0));
    let alert_app = Router::new()
        .route(
            "/alert",
            post(|State(cnt): State<Arc<AtomicUsize>>| async move {
                cnt.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }),
        )
        .with_state(alerts.clone());
    let alert_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let alert_addr = alert_listener.local_addr().unwrap();
    let alert_srv = tokio::spawn(async move {
        let _ = axum::serve(alert_listener, alert_app).await;
    });

    let cfg = BackupConfig {
        database_url: url,
        backend: BackupBackend::S3(
            S3Config::new(
                format!("http://{addr}"),
                "huginn-ci".into(),
                "auto".into(),
                "AKIA".into(),
                "SECRET".into(),
                3600,
            )
            .unwrap(),
        ),
        pg_dump_bin: std::env::var("PG_DUMP_BIN").unwrap_or_else(|_| "pg_dump".into()),
        tmp_root: std::env::temp_dir(),
        retry_base: Duration::from_millis(10),
        max_attempts: 2,
        alert_webhook_url: Some(format!("http://{alert_addr}/alert")),
    };

    // TC-007: Real pg_dump --snapshot + consistent JSON + HEAD verify + backup_history SUCCESS
    let backup_id = run_backup_cycle(&db, &cfg).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM backup_history WHERE backup_id=$1")
        .bind(&backup_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(status, "SUCCESS");

    let keys = uploaded_order.lock().unwrap().clone();
    let dump_key = keys
        .iter()
        .find(|k| k.ends_with("/database.dump"))
        .expect("database.dump uploaded")
        .clone();
    let dump_idx = keys.iter().position(|k| k == &dump_key).unwrap();
    let latest_key = format!("huginn-ci/projects/{project_id}/latest/context.json");
    let latest_idx = keys
        .iter()
        .position(|k| k == &latest_key)
        .expect("latest/context.json uploaded");
    assert!(
        dump_idx < latest_idx,
        "immutable backup must upload before latest pointer"
    );

    // Verify real pg_restore into a temporary database: context_version matches JSON & api_credentials is empty
    let dump_bytes = stored.lock().unwrap().get(&dump_key).unwrap().clone();
    let dump_tmp = std::env::temp_dir().join(format!("huginn-verify-{}.dump", Uuid::new_v4()));
    std::fs::write(&dump_tmp, &dump_bytes).unwrap();
    let restore_db_name = format!(
        "huginn_restore_{}",
        &Uuid::new_v4().simple().to_string()[..8]
    );
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE {restore_db_name}"
    )))
    .execute(&db)
    .await
    .unwrap();
    let mut restore_url = url::Url::parse(&cfg.database_url).unwrap();
    restore_url.set_path(&format!("/{restore_db_name}"));
    let restore_out = tokio::process::Command::new("pg_restore")
        .arg("--single-transaction")
        .arg("--no-owner")
        .arg("--no-privileges")
        .arg("-d")
        .arg(restore_url.as_str())
        .arg(&dump_tmp)
        .output()
        .await
        .unwrap();
    let _ = std::fs::remove_file(&dump_tmp);
    assert!(
        restore_out.status.success(),
        "pg_restore failed: {}",
        String::from_utf8_lossy(&restore_out.stderr)
    );
    let restore_pool = PgPool::connect(restore_url.as_str()).await.unwrap();
    let restored_ver: i64 = sqlx::query_scalar("SELECT context_version FROM projects WHERE id=$1")
        .bind(project_id)
        .fetch_one(&restore_pool)
        .await
        .unwrap();
    let cred_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM api_credentials")
        .fetch_one(&restore_pool)
        .await
        .unwrap();
    let idem_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM idempotency_keys")
        .fetch_one(&restore_pool)
        .await
        .unwrap();
    restore_pool.close().await;
    let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP DATABASE {restore_db_name}"
    )))
    .execute(&db)
    .await;

    let saved_latest = stored.lock().unwrap().get(&latest_key).unwrap().clone();
    let latest_json: serde_json::Value = serde_json::from_slice(&saved_latest).unwrap();
    assert_eq!(
        restored_ver,
        latest_json["context_version"].as_i64().unwrap()
    );
    assert_eq!(cred_rows, 0);
    assert_eq!(idem_rows, 0);

    // TC-019: Inject failure on the SAME S3 bucket -> FAILED in backup_history, alert fired, latest preserved
    fail_mode.store(true, Ordering::SeqCst);
    let before_failed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM backup_history WHERE status='FAILED'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(run_backup_cycle(&db, &cfg).await.is_err());
    assert_eq!(alerts.load(Ordering::SeqCst), 1);
    let after_failed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM backup_history WHERE status='FAILED'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(after_failed, before_failed + 1);
    assert_eq!(
        stored.lock().unwrap().get(&latest_key).unwrap(),
        &saved_latest
    );

    srv.abort();
    alert_srv.abort();
}

#[test]
fn rclone_config_validation_and_storage_uri() {
    assert!(RcloneConfig::new("no-colon".into(), "rclone".into(), None).is_err());
    assert!(RcloneConfig::new(":empty-remote".into(), "rclone".into(), None).is_err());
    assert!(RcloneConfig::new("-flag:path".into(), "rclone".into(), None).is_err());
    assert!(RcloneConfig::new("gdrive:../escape".into(), "rclone".into(), None).is_err());

    let rc = RcloneConfig::new("gdrive:Huginn-Backups/".into(), "rclone".into(), None).unwrap();
    assert_eq!(rc.remote, "gdrive:Huginn-Backups");
    assert_eq!(
        BackupBackend::Rclone(rc).storage_uri("b1"),
        "rclone://gdrive:Huginn-Backups/backups/b1/"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn rclone_uploader_retries_and_copies_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("huginn-rclone-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let src = dir.join("manifest.json");
    std::fs::write(&src, br#"{"ok":true}"#).unwrap();
    let count_file = dir.join("attempts.txt");
    let out_file = dir.join("copied.txt");
    let script = dir.join("fake-rclone.sh");
    std::fs::write(
        &script,
        format!(
            "#!/usr/bin/env bash\n\
             set -euo pipefail\n\
             n=0\n\
             [ -f \"{count}\" ] && n=$(cat \"{count}\")\n\
             n=$((n + 1))\n\
             echo \"$n\" > \"{count}\"\n\
             if [ \"$n\" -lt 2 ]; then echo 'transient error' >&2; exit 1; fi\n\
             while [ \"$#\" -gt 0 ]; do\n\
               if [ \"$1\" = \"--\" ]; then shift; break; fi\n\
               shift\n\
             done\n\
             cp \"$1\" \"{out}\"\n\
             echo \"$2\" > \"{dir}/dest.txt\"\n",
            count = count_file.display(),
            out = out_file.display(),
            dir = dir.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let rc = RcloneConfig::new(
        "gdrive:Huginn-Backups".into(),
        script.to_string_lossy().into_owned(),
        None,
    )
    .unwrap();
    let up =
        uploader::Uploader::from_backend(BackupBackend::Rclone(rc), Duration::from_millis(10), 3)
            .unwrap();
    up.put_file("backups/b1/manifest.json", &src, "application/json")
        .await
        .unwrap();

    assert_eq!(std::fs::read_to_string(&count_file).unwrap().trim(), "2");
    assert_eq!(
        std::fs::read_to_string(&out_file).unwrap(),
        r#"{"ok":true}"#
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("dest.txt"))
            .unwrap()
            .trim(),
        "gdrive:Huginn-Backups/backups/b1/manifest.json"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
