use backup_worker::{BackupConfig, run_backup_cycle, run_backup_cycle_cancellable};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use tcrs_core::s3::S3Config;

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let once = std::env::args().any(|a| a == "--once");
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required")?;
    let s3 = S3Config::from_env()
        .ok_or("S3_ENDPOINT, S3_BUCKET, S3_ACCESS_KEY_ID, S3_SECRET_ACCESS_KEY are required")?;
    let pg_dump_bin = std::env::var("PG_DUMP_BIN").unwrap_or_else(|_| "pg_dump".into());
    let tmp_root = std::env::var("BACKUP_TMP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let interval_secs = std::env::var("BACKUP_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|&v| v >= 60)
        .unwrap_or(10_800);
    let alert_webhook_url = std::env::var("BACKUP_ALERT_WEBHOOK_URL")
        .ok()
        .filter(|s| !s.trim().is_empty());

    let pool = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&database_url)
        .await?;

    let cfg = BackupConfig {
        database_url,
        s3,
        pg_dump_bin,
        tmp_root,
        retry_base: Duration::from_secs(5),
        max_attempts: 3,
        alert_webhook_url,
    };

    if once {
        match run_backup_cycle(&pool, &cfg).await {
            Ok(id) => {
                eprintln!(r#"{{"level":"INFO","event":"backup_succeeded","backup_id":"{id}"}}"#);
                pool.close().await;
                return Ok(());
            }
            Err(e) => {
                eprintln!(
                    r#"{{"level":"ERROR","event":"backup_failed","error":{:?}}}"#,
                    e
                );
                pool.close().await;
                std::process::exit(1);
            }
        }
    }

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        shutdown_signal().await;
        let _ = shutdown_tx.send(true);
    });
    let mut ticker = tokio::time::interval(Duration::from_secs(interval_secs));
    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => break,
            _ = ticker.tick() => {
                let res = run_backup_cycle_cancellable(&pool, &cfg, shutdown_rx.clone()).await;
                match res {
                    Ok(id) => eprintln!(r#"{{"level":"INFO","event":"backup_succeeded","backup_id":"{id}"}}"#),
                    Err(e) => eprintln!(r#"{{"level":"ERROR","event":"backup_failed","error":{:?}}}"#, e),
                }
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), pool.close()).await;
    Ok(())
}
