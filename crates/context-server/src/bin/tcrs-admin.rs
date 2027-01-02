use context_server::{
    MIGRATIONS, bootstrap, issue_key, pepper, recovery_begin_all, recovery_complete, revoke_key,
    revoke_member_keys, rotate_key, stats,
};
use sqlx::PgPool;

const USAGE: &str = "Usage:
  tcrs-admin migrate
  tcrs-admin bootstrap PROJECT_SLUG MEMBER_KEY DISPLAY_NAME ADMIN|MEMBER|READONLY
  tcrs-admin key issue PROJECT_SLUG MEMBER_KEY LABEL [EXPIRES_DAYS]
  tcrs-admin key revoke PROJECT_SLUG KEY_PREFIX
  tcrs-admin key revoke-member PROJECT_SLUG MEMBER_KEY
  tcrs-admin key rotate PROJECT_SLUG MEMBER_KEY LABEL [EXPIRES_DAYS]
  tcrs-admin recovery begin-all
  tcrs-admin recovery complete PROJECT_SLUG
  tcrs-admin stats PROJECT_SLUG [--days N] [--json]";

fn parse_days(raw: Option<&String>) -> Result<Option<i32>, &'static str> {
    match raw {
        None => Ok(None),
        Some(s) => s
            .parse::<i32>()
            .map(Some)
            .map_err(|_| "INVALID_EXPIRES_DAYS"),
    }
}

fn parse_stats_args(args: &[String]) -> Result<(&str, Option<i32>, bool), &'static str> {
    let Some(slug) = args.get(1).map(String::as_str) else {
        return Err(USAGE);
    };
    if slug.is_empty() || slug.starts_with('-') {
        return Err(USAGE);
    }
    let mut days = None;
    let mut as_json = false;
    let mut i = 2;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                as_json = true;
                i += 1;
            }
            "--days" => {
                let Some(val) = args.get(i + 1) else {
                    return Err(USAGE);
                };
                let parsed = val.parse::<i32>().map_err(|_| "INVALID_DAYS")?;
                if !(1..=365).contains(&parsed) {
                    return Err("INVALID_DAYS");
                }
                days = Some(parsed);
                i += 2;
            }
            _ => return Err(USAGE),
        }
    }
    Ok((slug, days, as_json))
}

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let db = PgPool::connect(&std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL required")?)
        .await
        .map_err(|_| "database unavailable")?;

    // Run read-only stats BEFORE MIGRATIONS.run so read-only DB roles are supported.
    if args.first().map(String::as_str) == Some("stats") {
        let (slug, days, as_json) = parse_stats_args(&args)?;
        let report = stats::project_stats(&db, slug, days)
            .await
            .map_err(|e| e.code)?;
        if as_json {
            let out = serde_json::to_string_pretty(&report).map_err(|_| "SERIALIZE_FAILED")?;
            println!("{out}");
        } else {
            print!("{}", stats::render_markdown(&report));
        }
        return Ok(());
    }

    MIGRATIONS.run(&db).await.map_err(|_| "migration failed")?;

    match args.first().map(String::as_str) {
        Some("migrate") if args.len() == 1 => {
            println!("migrated");
        }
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
            Some("revoke-member") if args.len() == 4 => {
                let (keys, codes) = revoke_member_keys(&db, &args[2], &args[3])
                    .await
                    .map_err(|e| e.code)?;
                println!("revoked_keys={keys} deleted_oauth_codes={codes}");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_stats_args_validates_flags() {
        let s = |v: &[&str]| v.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            parse_stats_args(&s(&["stats", "jobscord"])),
            Ok(("jobscord", None, false))
        );
        assert_eq!(
            parse_stats_args(&s(&["stats", "jobscord", "--days", "30", "--json"])),
            Ok(("jobscord", Some(30), true))
        );
        assert_eq!(
            parse_stats_args(&s(&["stats", "jobscord", "--days", "0"])),
            Err("INVALID_DAYS")
        );
        assert_eq!(
            parse_stats_args(&s(&["stats", "jobscord", "--days", "366"])),
            Err("INVALID_DAYS")
        );
        assert_eq!(parse_stats_args(&s(&["stats", "--json"])), Err(USAGE));
    }
}
