use context_server::{
    MIGRATIONS, bootstrap, issue_key, pepper, recovery_begin_all, recovery_complete, revoke_key,
    rotate_key,
};
use sqlx::PgPool;

const USAGE: &str = "Usage:
  tcrs-admin bootstrap PROJECT_SLUG MEMBER_KEY DISPLAY_NAME ADMIN|MEMBER|READONLY
  tcrs-admin key issue PROJECT_SLUG MEMBER_KEY LABEL [EXPIRES_DAYS]
  tcrs-admin key revoke PROJECT_SLUG KEY_PREFIX
  tcrs-admin key rotate PROJECT_SLUG MEMBER_KEY LABEL [EXPIRES_DAYS]
  tcrs-admin recovery begin-all
  tcrs-admin recovery complete PROJECT_SLUG";

fn parse_days(raw: Option<&String>) -> Result<Option<i32>, &'static str> {
    match raw {
        None => Ok(None),
        Some(s) => s
            .parse::<i32>()
            .map(Some)
            .map_err(|_| "INVALID_EXPIRES_DAYS"),
    }
}

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let db = PgPool::connect(&std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL required")?)
        .await
        .map_err(|_| "database unavailable")?;
    MIGRATIONS.run(&db).await.map_err(|_| "migration failed")?;

    match args.first().map(String::as_str) {
        Some("bootstrap") => {
            let [_, slug, member, name, role] = args.as_slice() else {
                return Err(USAGE);
            };
            let secret = pepper().ok_or("SERVER_PEPPER must contain at least 32 bytes")?;
            let raw = bootstrap(&db, &secret, slug, member, name.clone(), role)
                .await
                .map_err(|e| e.code)?;
            println!("{raw}");
        }
        Some("key") => match args.get(1).map(String::as_str) {
            Some("issue") if matches!(args.len(), 5 | 6) => {
                let secret = pepper().ok_or("SERVER_PEPPER must contain at least 32 bytes")?;
                let days = parse_days(args.get(5))?;
                let raw = issue_key(&db, &secret, &args[2], &args[3], args[4].clone(), days)
                    .await
                    .map_err(|e| e.code)?;
                println!("{raw}");
            }
            Some("rotate") if matches!(args.len(), 5 | 6) => {
                let secret = pepper().ok_or("SERVER_PEPPER must contain at least 32 bytes")?;
                let days = parse_days(args.get(5))?;
                let raw = rotate_key(&db, &secret, &args[2], &args[3], args[4].clone(), days)
                    .await
                    .map_err(|e| e.code)?;
                println!("{raw}");
            }
            Some("revoke") if args.len() == 4 => {
                revoke_key(&db, &args[2], &args[3])
                    .await
                    .map_err(|e| e.code)?;
                println!("revoked");
            }
            _ => return Err(USAGE),
        },
        Some("recovery") => match args.get(1).map(String::as_str) {
            Some("begin-all") if args.len() == 2 => {
                let count = recovery_begin_all(&db).await.map_err(|e| e.code)?;
                println!("reconciling={count}");
            }
            Some("complete") if args.len() == 3 => {
                recovery_complete(&db, &args[2]).await.map_err(|e| e.code)?;
                println!("normal");
            }
            _ => return Err(USAGE),
        },
        _ => return Err(USAGE),
    }
    Ok(())
}
