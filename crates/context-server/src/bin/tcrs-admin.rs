use context_server::{MIGRATIONS, bootstrap, pepper};
use sqlx::PgPool;

#[tokio::main]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let usage = "tcrs-admin bootstrap PROJECT_SLUG MEMBER_KEY DISPLAY_NAME ADMIN|MEMBER|READONLY";
    let [action, slug, member, name, role] = args.as_slice() else {
        return Err(usage);
    };
    if action != "bootstrap" {
        return Err(usage);
    }
    let secret = pepper().ok_or("SERVER_PEPPER must contain at least 32 bytes")?;
    let db = PgPool::connect(&std::env::var("DATABASE_URL").map_err(|_| "DATABASE_URL required")?)
        .await
        .map_err(|_| "database unavailable")?;
    MIGRATIONS.run(&db).await.map_err(|_| "migration failed")?;
    let raw = bootstrap(&db, &secret, slug, member, name.clone(), role)
        .await
        .map_err(|e| e.code)?;
    println!("{raw}");
    Ok(())
}
