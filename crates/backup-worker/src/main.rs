use backup_worker::{
    BackupBackend, BackupConfig, RcloneConfig, run_backup_cycle, run_backup_cycle_cancellable,
};
use sqlx::postgres::PgPoolOptions;
use std::time::Duration;
use tcrs_core::s3::S3Config;

struct CliArgs {
    once: bool,
    backend: Option<String>,
    rclone_remote: Option<String>,
    rclone_config: Option<String>,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut once = false;
    let mut backend = None;
    let mut rclone_remote = None;
    let mut rclone_config = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--help" || arg == "-h" {
            eprintln!(
                "Usage: backup-worker [--once] [--backend s3|rclone] [--rclone-remote <remote:path>] [--rclone-config <path>]\n\
                 Env: DATABASE_URL, BACKUP_BACKEND (s3|rclone), S3_*, RCLONE_REMOTE, RCLONE_CONFIG, RCLONE_BIN, BACKUP_INTERVAL_SECS"
            );
            std::process::exit(0);
        } else if arg == "--once" {
            once = true;
        } else if arg == "--backend" {
            backend = Some(
                args.next()
                    .ok_or("--backend requires a value (s3|rclone)")?,
            );
        } else if let Some(val) = arg.strip_prefix("--backend=") {
            backend = Some(val.to_owned());
        } else if arg == "--rclone-remote" {
            rclone_remote = Some(
                args.next()
                    .ok_or("--rclone-remote requires a value (e.g. gdrive:Huginn-Backups)")?,
            );
        } else if let Some(val) = arg.strip_prefix("--rclone-remote=") {
            rclone_remote = Some(val.to_owned());
        } else if arg == "--rclone-config" {
            rclone_config = Some(args.next().ok_or("--rclone-config requires a path")?);
        } else if let Some(val) = arg.strip_prefix("--rclone-config=") {
            rclone_config = Some(val.to_owned());
        } else {
            return Err(format!("unknown argument: {arg} (use --help for usage)"));
        }
    }
    Ok(CliArgs {
        once,
        backend,
        rclone_remote,
        rclone_config,
    })
}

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
    let cli = parse_args()?;
    let database_url = std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL is required")?;
    let backend_name = cli
        .backend
        .or_else(|| std::env::var("BACKUP_BACKEND").ok())
        .unwrap_or_else(|| "s3".into())
        .trim()
        .to_ascii_lowercase();
    let backend = match backend_name.as_str() {
        "s3" => BackupBackend::S3(S3Config::from_env().ok_or(
            "S3_ENDPOINT, S3_BUCKET, S3_ACCESS_KEY_ID, S3_SECRET_ACCESS_KEY are required for --backend s3",
        )?),
        "rclone" => {
            let remote = cli
                .rclone_remote
                .or_else(|| std::env::var("RCLONE_REMOTE").ok())
                .ok_or("RCLONE_REMOTE or --rclone-remote is required for --backend rclone")?;
            let bin = std::env::var("RCLONE_BIN").unwrap_or_else(|_| "rclone".into());
            let cfg_path = cli
                .rclone_config
                .or_else(|| std::env::var("RCLONE_CONFIG").ok());
            BackupBackend::Rclone(RcloneConfig::new(remote, bin, cfg_path)?)
        }
        other => {
            return Err(format!(
                "unsupported backup backend '{other}' (expected 's3' or 'rclone')"
            )
            .into());
        }
    };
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
        backend,
        pg_dump_bin,
        tmp_root,
        retry_base: Duration::from_secs(5),
        max_attempts: 3,
        alert_webhook_url,
    };

    if cli.once {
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
