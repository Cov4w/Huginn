use super::*;
use sqlx::Acquire;

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_schema() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    assert_eq!(ready(&db, true).await, Ok("ready"));
    assert_eq!(
        ready(&db, false).await,
        Err(StatusCode::SERVICE_UNAVAILABLE)
    );
    let mut tx = db.begin().await.unwrap();
    sqlx::raw_sql("
            SET LOCAL TIME ZONE 'Asia/Seoul';
            INSERT INTO projects(slug,name,server_epoch) VALUES ('test-a','A','epoch'),('test-b','B','epoch');
            INSERT INTO members(external_key,display_name) VALUES ('test-user','Tester');
            INSERT INTO project_members SELECT p.id,m.id,'MEMBER',now() FROM projects p,members m WHERE p.slug='test-a' AND m.external_key='test-user';
            INSERT INTO tasks(project_id,display_id,member_id,agent_client,feature_key,feature_title,status)
              SELECT p.id,'TASK-0001',m.id,'codex','login','Login','STALE' FROM projects p,members m WHERE p.slug='test-a' AND m.external_key='test-user';
        ").execute(&mut *tx).await.unwrap();
    let correct_time: bool =
        sqlx::query_scalar("SELECT created_at=now() FROM projects WHERE slug='test-a'")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert!(correct_time);
    let mut savepoint = tx.begin().await.unwrap();
    let duplicate = sqlx::query("INSERT INTO tasks(project_id,display_id,member_id,agent_client,feature_key,feature_title,status)
          SELECT id,'TASK-0002',(SELECT id FROM members WHERE external_key='test-user'),'codex','login','Login','IN_PROGRESS' FROM projects WHERE slug='test-a'")
          .execute(&mut *savepoint).await.unwrap_err();
    assert!(duplicate.as_database_error().unwrap().is_unique_violation());
    savepoint.rollback().await.unwrap();
    let cross_project = sqlx::query("INSERT INTO task_scopes(project_id,task_id,scope_type,normalized_path)
          SELECT b.id,t.id,'PATH','src' FROM projects b,tasks t JOIN projects a ON t.project_id=a.id WHERE b.slug='test-b' AND a.slug='test-a'")
          .execute(&mut *tx).await.unwrap_err();
    assert!(
        cross_project
            .as_database_error()
            .unwrap()
            .is_foreign_key_violation()
    );
    tx.rollback().await.unwrap();
    db.close().await;
    assert_eq!(ready(&db, true).await, Err(StatusCode::SERVICE_UNAVAILABLE));
}

use context_server::{bootstrap, issue_key, recovery_complete, revoke_key, rotate_key};
use tower::ServiceExt;
use uuid::Uuid;

async fn http(
    app: &Router,
    method: &str,
    url: &str,
    key: &str,
    idem: &str,
    data: Value,
) -> (u16, Value) {
    let req = Request::builder()
        .method(method)
        .uri(url)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {key}"))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .header("idempotency-key", idem)
        .body(axum::body::Body::from(data.to_string()))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| panic!("HTTP {status}: {}", String::from_utf8_lossy(&bytes))),
    )
}
async fn tool(app: &Router, key: &str, name: &str, args: Value) -> Value {
    let (status,v)=http(app,"POST","/mcp",key,"unused",json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":args}})).await;
    assert_eq!(status, 200, "{v}");
    assert!(v["result"]["structuredContent"].is_object(), "{v}");
    v["result"]["structuredContent"].clone()
}

#[tokio::test]
async fn transports_reject_cross_project_before_database_access() {
    let pool = PgPool::connect_lazy("postgres://localhost/test").unwrap();
    pool.close().await;
    let actor = Actor {
        project: Uuid::new_v4(),
        slug: "local".into(),
        member: Uuid::new_v4(),
        role: "MEMBER".into(),
    };
    let router = routes(pool.clone(), None, build_instructions(None))
        .layer(axum::Extension(actor))
        .with_state(pool.clone());
    let mcp = tool(
        &router,
        "unused",
        "get_context",
        json!({"project_id":"other"}),
    )
    .await;
    let (status, rest) = http(
        &router,
        "GET",
        "/api/v1/projects/other/context",
        "unused",
        "unused",
        json!({}),
    )
    .await;
    assert_eq!(status, 403);
    assert_eq!(mcp["error"]["code"], "FORBIDDEN_PROJECT");
    assert_eq!(rest["error"]["code"], mcp["error"]["code"]);
    for (method, suffix, payload) in [
        (
            "POST",
            "start",
            json!({"feature_key":"a","feature_title":"a","agent_client":"a","scope":[{"type":"PATH","path":"src"}]}),
        ),
        (
            "PATCH",
            "TASK-0001",
            json!({"expected_version":1,"server_epoch":"epoch"}),
        ),
        (
            "POST",
            "TASK-0001/complete",
            json!({"expected_version":1,"server_epoch":"epoch","summary":"done"}),
        ),
        (
            "POST",
            "TASK-0001/cancel",
            json!({"expected_version":1,"server_epoch":"epoch","cancel_reason":"done","termination_reason":"FAILED"}),
        ),
        (
            "POST",
            "check-conflict",
            json!({"feature_key":"a","scope":[{"type":"PATH","path":"src"}]}),
        ),
    ] {
        let (status, v) = http(
            &router,
            method,
            &format!("/api/v1/projects/other/tasks/{suffix}"),
            "unused",
            "request-1",
            payload,
        )
        .await;
        assert_eq!(status, 403, "{suffix}: {v}");
    }
    let closed = app(pool, None);
    assert_eq!(
        http(&closed, "POST", "/mcp", "unused", "unused", json!({}))
            .await
            .0,
        503
    );
}

#[tokio::test]
async fn request_timeout_returns_504() {
    let slow = Router::new()
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(120)).await;
                "ok"
            }),
        )
        .layer(middleware::from_fn(|req, next| {
            request_timeout(Duration::from_millis(20), req, next)
        }));
    let (status, body) = http(&slow, "GET", "/slow", "unused", "unused", json!({})).await;
    assert_eq!(status, 504);
    assert_eq!(body["error"]["code"], "REQUEST_TIMEOUT");
}

#[tokio::test]
async fn origin_allowlist_and_write_classification() {
    assert!(is_write_request(
        &Method::POST,
        "/api/v1/projects/p/tasks/start",
        b"{}"
    ));
    assert!(!is_write_request(
        &Method::GET,
        "/api/v1/projects/p/context",
        b""
    ));
    assert!(!is_write_request(
        &Method::POST,
        "/api/v1/projects/p/tasks/check-conflict",
        b"{}"
    ));
    assert!(is_write_request(
        &Method::POST,
        "/mcp",
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"start_task","arguments":{}}}"#
    ));
    assert!(!is_write_request(
        &Method::POST,
        "/mcp",
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"get_context","arguments":{}}}"#
    ));

    let pool = PgPool::connect_lazy("postgres://localhost/test").unwrap();
    let mut origins = HashSet::new();
    origins.insert("https://huginn.example.com".into());
    let router = app_with_config(pool, None, origins);
    let req_bad = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("origin", "https://evil.example.com")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(router.clone().oneshot(req_bad).await.unwrap().status(), 403);
    let req_ok = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("origin", "https://huginn.example.com")
        .body(axum::body::Body::empty())
        .unwrap();
    // Allowed origin proceeds past origin check to auth (503 since secret is None)
    assert_eq!(router.clone().oneshot(req_ok).await.unwrap().status(), 503);
    // Duplicate Origin headers must be rejected with 403
    let req_dup = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("origin", "https://huginn.example.com")
        .header("origin", "https://huginn.example.com")
        .body(axum::body::Body::empty())
        .unwrap();
    assert_eq!(router.oneshot(req_dup).await.unwrap().status(), 403);
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_transport_lifecycle() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("p-{secret}");
    let key = bootstrap(&db, &secret, &slug, &secret, "Owner".into(), "MEMBER")
        .await
        .unwrap();
    assert_eq!(
        bootstrap(&db, &secret, &slug, &secret, "Owner".into(), "ADMIN")
            .await
            .unwrap_err()
            .code,
        "ALREADY_BOOTSTRAPPED"
    );
    let peer = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("other-{secret}"),
        "Peer".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    let reader = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("read-{secret}"),
        "Reader".into(),
        "READONLY",
    )
    .await
    .unwrap();
    let other = bootstrap(
        &db,
        &secret,
        &format!("b-{secret}"),
        &secret,
        "Owner".into(),
        "ADMIN",
    )
    .await
    .unwrap();
    let app = app_with_limiter(
        db.clone(),
        Some(secret.clone()),
        HashSet::new(),
        RateLimiter::with_bursts(100.0, 100.0),
    );
    let base = format!("/api/v1/projects/{slug}/tasks");
    let start = format!("{base}/start");
    let mut data = json!({"feature_key":"Auth Login","feature_title":"Log\nin\u{202e}","agent_client":"codex","scope":[{"type":"PATH","path":"./src//auth/"}]});
    for (k, expected) in [("invalid", 401), (&other, 403), (&reader, 403)] {
        assert_eq!(
            http(&app, "POST", &start, k, "request-1", data.clone())
                .await
                .0,
            expected
        )
    }
    let (status, first) = http(&app, "POST", &start, &key, "request-1", data.clone()).await;
    assert_eq!(status, 201, "{first}");
    assert_eq!(first["task_id"], "TASK-0001");
    let epoch = &first["server_epoch"];
    data["idempotency_key"] = json!("request-1");
    data["scope"][0]["path"] = json!("src/auth");
    assert_eq!(tool(&app, &key, "start_task", data.clone()).await, first);
    data["feature_key"] = json!("other");
    assert_eq!(
        tool(&app, &key, "start_task", data.clone()).await["error"]["code"],
        "IDEMPOTENCY_KEY_CONFLICT"
    );
    data["idempotency_key"] = json!("request-2");
    data["scope"][0]["path"] = json!("src");
    assert_eq!(
        tool(&app, &peer, "start_task", data.clone()).await["error"]["code"],
        "SCOPE_OVERLAP"
    );
    let check = tool(
        &app,
        &reader,
        "check_conflict",
        json!({"feature_key":"other","scope":[{"type":"PATH","path":"src/auth/lib.rs"}]}),
    )
    .await;
    assert_eq!(check["has_conflict"], true);
    assert_eq!(
        tool(&app, &other, "get_context", json!({})).await["active_tasks"],
        json!([])
    );
    data["scope"][0]["path"] = json!("tests");
    let second = tool(&app, &peer, "start_task", data.clone()).await;
    assert_eq!(second["context_version"], 2, "{second}");
    let url = format!("{base}/TASK-0001");
    let mut patch = json!({"expected_version":1,"server_epoch":epoch,"status":"PAUSED"});
    assert_eq!(
        http(&app, "PATCH", &url, &peer, "request-3", patch.clone())
            .await
            .0,
        403
    );
    patch["add_scopes"] = json!([{"type":"PATH","path":"tests/a"}]);
    patch["remove_scopes"] = json!([{"type":"PATH","path":"src/auth"}]);
    assert_eq!(
        http(&app, "PATCH", &url, &key, "request-3", patch.clone())
            .await
            .0,
        409
    );
    let task = tool(
        &app,
        &key,
        "get_task",
        json!({"task_id":"TASK-0001","include_events":true}),
    )
    .await;
    assert_eq!(task["feature_title"], "Login");
    assert_eq!(task["scope"][0]["path"], "src/auth");
    assert_eq!(task["events"].as_array().unwrap().len(), 1);
    patch["add_scopes"][0]["path"] = json!("api");
    assert_eq!(
        http(&app, "PATCH", &url, &key, "request-3", patch.clone())
            .await
            .1["task_version"],
        2
    );
    assert_eq!(
        http(&app, "PATCH", &url, &key, "request-4", patch.clone())
            .await
            .1["error"]["code"],
        "TASK_VERSION_MISMATCH"
    );
    patch["server_epoch"] = json!("old");
    assert_eq!(
        http(&app, "PATCH", &url, &key, "request-4", patch).await.1["error"]["code"],
        "SERVER_EPOCH_MISMATCH"
    );
    let page = tool(&app, &reader, "list_tasks", json!({"limit":1})).await;
    assert_eq!(page["tasks"][0]["status"], "PAUSED", "{page}");
    let cancel = json!({"server_epoch":epoch,"expected_version":1,"termination_reason":"FAILED","cancel_reason":"testing"});
    let cancelled = http(
        &app,
        "POST",
        &format!("{base}/TASK-0002/cancel"),
        &peer,
        "request-5",
        cancel,
    )
    .await;
    assert_eq!(cancelled.1["status"], "CANCELLED");
    assert!(cancelled.1["completed_at"].is_null());
    let next = tool(
        &app,
        &reader,
        "list_tasks",
        json!({"limit":1,"cursor":page["pagination"]["next_cursor"],"as_of_context_version":3}),
    )
    .await;
    assert_eq!(next["tasks"][0]["status"], "IN_PROGRESS", "{next}");
    let complete = json!({"server_epoch":epoch,"expected_version":2,"summary":"done","test_result":{"status":"PASSED"},"commit_hash":"a".repeat(40),"changed_files":vec!["file";51]});
    let receipt = http(
        &app,
        "POST",
        &format!("{url}/complete"),
        &key,
        "request-6",
        complete.clone(),
    )
    .await;
    assert_eq!(receipt.1["verification_level"], "TEST_VERIFIED");
    assert!(receipt.1["completed_at"].is_string());
    assert_eq!(
        receipt,
        http(
            &app,
            "POST",
            &format!("{url}/complete"),
            &key,
            "request-6",
            complete
        )
        .await
    );
    let ctx = tool(&app, &reader, "get_context", json!({"scope_prefix":"api"})).await;
    assert_eq!(ctx["context_version"], 5);
    assert_eq!(ctx["completed_tasks"][0]["changed_files_total"], 51);
    assert_eq!(ctx["_trust_boundary"], tcrs_core::TRUST);
    assert_eq!(ctx["active_tasks"], json!([]));
    data["idempotency_key"] = json!("request-7");
    data["scope"] = json!([{"type":"PATH","path":"api"},{"type":"PATH","path":"tests"}]);
    assert_eq!(
        tool(&app, &key, "start_task", data).await["task_id"],
        "TASK-0003"
    );
    sqlx::query("UPDATE tasks SET status='STALE',version=version+1 WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND display_id='TASK-0003'")
        .bind(&slug).execute(&db).await.unwrap();
    let stale = json!({"task_id":"TASK-0003","idempotency_key":"request-9","server_epoch":epoch,"expected_version":2,"summary":"late"});
    assert_eq!(
        tool(&app, &key, "complete_task", stale).await["error"]["code"],
        "INVALID_STATE_TRANSITION"
    );
    let resume = json!({"task_id":"TASK-0003","idempotency_key":"request-10","server_epoch":epoch,"expected_version":2,"status":"IN_PROGRESS"});
    assert_eq!(
        tool(&app, &key, "update_task", resume).await["task_version"],
        3
    );
    sqlx::query("UPDATE api_credentials SET revoked_at=now() WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND member_id=(SELECT id FROM members WHERE external_key=$2)")
        .bind(&slug).bind(format!("read-{secret}")).execute(&db).await.unwrap();
    assert_eq!(
        http(&app, "GET", &base, &reader, "unused", json!({}))
            .await
            .0,
        401
    );
    sqlx::query("UPDATE projects SET recovery_state='RECONCILING' WHERE slug=$1")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(
        tool(&app, &key, "get_context", json!({})).await["read_only"],
        true
    );
    assert_eq!(tool(&app,&key,"update_task",json!({"task_id":"TASK-0003","idempotency_key":"request-8","server_epoch":epoch,"expected_version":1})).await["error"]["code"],"PROJECT_RECONCILING");
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_concurrent_start_task_tc010() {
    let db = PgPoolOptions::new()
        .max_connections(20)
        .connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("race-{secret}");
    let mut keys = Vec::with_capacity(20);
    for i in 0..20 {
        let key = bootstrap(
            &db,
            &secret,
            &slug,
            &format!("race-user-{i}-{secret}"),
            format!("User{i}"),
            "MEMBER",
        )
        .await
        .unwrap();
        keys.push(key);
    }
    let app = app(db.clone(), Some(secret));
    let start_url = format!("/api/v1/projects/{slug}/tasks/start");
    let mut set = tokio::task::JoinSet::new();
    for (i, key) in keys.into_iter().enumerate() {
        let app = app.clone();
        let url = start_url.clone();
        set.spawn(async move {
            let scope_path = match i % 3 {
                0 => "backend/auth",
                1 => "backend/auth/service.rs",
                _ => "backend",
            };
            let payload = json!({
                "feature_key": format!("race-feat-{i}"),
                "feature_title": format!("Race Task {i}"),
                "agent_client": "codex",
                "scope": [{"type": "PATH", "path": scope_path}]
            });
            http(
                &app,
                "POST",
                &url,
                &key,
                &format!("race-idem-{i:02}"),
                payload,
            )
            .await
        });
    }
    let mut created = 0usize;
    let mut conflicted = 0usize;
    while let Some(res) = set.join_next().await {
        let (status, body) = res.unwrap();
        match status {
            201 => created += 1,
            409 => {
                assert_eq!(body["error"]["code"], "SCOPE_OVERLAP", "{body}");
                conflicted += 1;
            }
            other => panic!("unexpected status {other}: {body}"),
        }
    }
    assert_eq!(created, 1);
    assert_eq!(conflicted, 19);
    let db_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM tasks WHERE project_id=(SELECT id FROM projects WHERE slug=$1)
         AND status IN ('IN_PROGRESS','PAUSED','STALE')",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(db_count, 1);
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_soft_and_hard_conflicts_tc011() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("soft-{secret}");
    let key_a = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("a-{secret}"),
        "A".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    let key_b = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("b-{secret}"),
        "B".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    sqlx::query("UPDATE projects SET soft_conflict_patterns = '[\"Cargo.toml\",\"migrations\"]'::jsonb WHERE slug=$1")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();
    let app = app(db.clone(), Some(secret));
    let start_url = format!("/api/v1/projects/{slug}/tasks/start");

    // Task A reserves Cargo.toml (soft) + src/auth (hard)
    let (st, _) = http(
        &app,
        "POST",
        &start_url,
        &key_a,
        "soft-req-1",
        json!({
            "feature_key": "feat-a",
            "feature_title": "Task A",
            "agent_client": "codex",
            "scope": [
                {"type": "PATH", "path": "Cargo.toml"},
                {"type": "PATH", "path": "src/auth"}
            ]
        }),
    )
    .await;
    assert_eq!(st, 201);

    // 1. Soft-only overlap without acknowledge -> 409 SOFT_CONFLICT_REQUIRES_CONFIRMATION
    let (st, body) = http(
        &app,
        "POST",
        &start_url,
        &key_b,
        "soft-req-2",
        json!({
            "feature_key": "feat-b",
            "feature_title": "Task B",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "Cargo.toml"}]
        }),
    )
    .await;
    assert_eq!(st, 409, "{body}");
    assert_eq!(body["error"]["code"], "SOFT_CONFLICT_REQUIRES_CONFIRMATION");
    assert_eq!(
        body["error"]["details"]["conflicting_tasks"][0]["severity"],
        "SOFT"
    );

    // 2. Mixed Soft + Hard overlap WITH acknowledge -> MUST still reject as 409 SCOPE_OVERLAP (Hard wins!)
    let (st, body) = http(
        &app,
        "POST",
        &start_url,
        &key_b,
        "soft-req-3",
        json!({
            "feature_key": "feat-b",
            "feature_title": "Task B",
            "agent_client": "codex",
            "scope": [
                {"type": "PATH", "path": "Cargo.toml"},
                {"type": "PATH", "path": "src/auth/service.rs"}
            ],
            "acknowledge_soft_conflict": true,
            "override_reason": "trying to bypass hard"
        }),
    )
    .await;
    assert_eq!(st, 409, "{body}");
    assert_eq!(body["error"]["code"], "SCOPE_OVERLAP");

    // 3. Soft-only overlap WITH acknowledge + reason -> 201 + warnings + SOFT_CONFLICT_OVERRIDDEN event
    let (st, body) = http(
        &app,
        "POST",
        &start_url,
        &key_b,
        "soft-req-4",
        json!({
            "feature_key": "feat-b",
            "feature_title": "Task B",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "Cargo.toml"}],
            "acknowledge_soft_conflict": true,
            "override_reason": "adding dependency"
        }),
    )
    .await;
    assert_eq!(st, 201, "{body}");
    assert_eq!(body["warnings"].as_array().unwrap().len(), 1);
    let override_payload: Value = sqlx::query_scalar(
        "SELECT payload FROM task_events WHERE project_id=(SELECT id FROM projects WHERE slug=$1)
         AND event_type='SOFT_CONFLICT_OVERRIDDEN'",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(override_payload["override_reason"], "adding dependency");
    assert!(override_payload.get("task").is_none());
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_stale_sweep_and_cleanup_tc013() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("stale-{secret}");
    let key = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("u-{secret}"),
        "User".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    let admin = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("adm-{secret}"),
        "Admin".into(),
        "ADMIN",
    )
    .await
    .unwrap();
    let peer = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("peer-{secret}"),
        "Peer".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    let app = app(db.clone(), Some(secret));
    let start_url = format!("/api/v1/projects/{slug}/tasks/start");

    let (st, started) = http(
        &app,
        "POST",
        &start_url,
        &key,
        "stale-req-1",
        json!({
            "feature_key": "stale-feat",
            "feature_title": "Stale Task",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/stale"}]
        }),
    )
    .await;
    assert_eq!(st, 201);
    let epoch = started["server_epoch"].as_str().unwrap().to_owned();

    // Create a second PAUSED task to verify 72h PAUSED threshold boundary
    let (st, _) = http(
        &app,
        "POST",
        &start_url,
        &peer,
        "stale-paused-1",
        json!({
            "feature_key": "paused-feat",
            "feature_title": "Paused Task",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/paused"}]
        }),
    )
    .await;
    assert_eq!(st, 201);
    let (st, _) = http(
        &app,
        "PATCH",
        &format!("/api/v1/projects/{slug}/tasks/TASK-0002"),
        &peer,
        "stale-paused-2",
        json!({"expected_version": 1, "server_epoch": epoch, "status": "PAUSED"}),
    )
    .await;
    assert_eq!(st, 200);

    // Backdate TASK-0001 (IN_PROGRESS) 25h, TASK-0002 (PAUSED) 25h, and stale-req-1 25h
    sqlx::query("UPDATE tasks SET last_heartbeat_at = NOW() - INTERVAL '25 hours' WHERE project_id=(SELECT id FROM projects WHERE slug=$1)")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();
    sqlx::query("UPDATE idempotency_keys SET created_at = NOW() - INTERVAL '25 hours' WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND key='stale-req-1'")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();

    // First sweep: TASK-0001 becomes STALE (25h > 24h), TASK-0002 stays PAUSED (25h < 72h)
    let swept = sweep_stale_tasks(&db).await.unwrap();
    assert!(swept >= 1);
    let detail = tool(
        &app,
        &key,
        "get_task",
        json!({"task_id": "TASK-0001", "include_events": true}),
    )
    .await;
    assert_eq!(detail["status"], "STALE");
    assert_eq!(detail["task_version"], 2);
    assert_eq!(detail["events"][0]["event_type"], "TASK_STALE");
    assert!(detail["events"][0]["actor_member_id"].is_null());
    let paused_detail = tool(&app, &peer, "get_task", json!({"task_id": "TASK-0002"})).await;
    assert_eq!(paused_detail["status"], "PAUSED");

    // Backdate TASK-0002 (PAUSED) 73h -> now swept to STALE
    sqlx::query("UPDATE tasks SET last_heartbeat_at = NOW() - INTERVAL '73 hours' WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND display_id='TASK-0002'")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();
    assert!(sweep_stale_tasks(&db).await.unwrap() >= 1);
    let paused_stale = tool(&app, &peer, "get_task", json!({"task_id": "TASK-0002"})).await;
    assert_eq!(paused_stale["status"], "STALE");

    // While TASK-0001 is STALE, peer cannot reserve overlapping scope
    let (st, blocked) = http(
        &app,
        "POST",
        &start_url,
        &peer,
        "stale-block-1",
        json!({
            "feature_key": "peer-overlap",
            "feature_title": "Overlap",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/stale/file.rs"}]
        }),
    )
    .await;
    assert_eq!(st, 409, "{blocked}");
    assert_eq!(blocked["error"]["code"], "SCOPE_OVERLAP");

    // Zombie client with old version=1 gets TASK_VERSION_MISMATCH
    let (st, err) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/TASK-0001/complete"),
        &key,
        "stale-req-2",
        json!({"expected_version": 1, "server_epoch": epoch, "summary": "zombie"}),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(err["error"]["code"], "TASK_VERSION_MISMATCH");

    // Admin reclaims STALE task
    let (st, reclaimed) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/TASK-0001/cancel"),
        &admin,
        "stale-req-3",
        json!({
            "expected_version": 2,
            "server_epoch": epoch,
            "termination_reason": "RECLAIMED_STALE",
            "cancel_reason": "abandoned session"
        }),
    )
    .await;
    assert_eq!(st, 200, "{reclaimed}");
    assert_eq!(reclaimed["status"], "CANCELLED");
    assert!(reclaimed["completed_at"].is_null());

    // Zombie client after reclaim with pre-reclaim version=2 gets TASK_VERSION_MISMATCH
    let (st, post_reclaim) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/TASK-0001/complete"),
        &key,
        "stale-req-4",
        json!({"expected_version": 2, "server_epoch": epoch, "summary": "zombie-after-reclaim"}),
    )
    .await;
    assert_eq!(st, 409);
    assert_eq!(post_reclaim["error"]["code"], "TASK_VERSION_MISMATCH");

    // Cleanup deletes expired stale-req-1 while keeping fresh stale-req-3
    let deleted = cleanup_idempotency_keys(&db, 24).await.unwrap();
    assert!(deleted >= 1);
    let old_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM idempotency_keys WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND key='stale-req-1')",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    let fresh_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM idempotency_keys WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND key='stale-req-3')",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(!old_exists);
    assert!(fresh_exists);
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_key_lifecycle_and_rate_limit() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("sec-{secret}");
    let ext = format!("dev-{secret}");
    let k1 = bootstrap(&db, &secret, &slug, &ext, "Dev".into(), "MEMBER")
        .await
        .unwrap();
    let k2 = issue_key(&db, &secret, &slug, &ext, "ci-key".into(), Some(30))
        .await
        .unwrap();
    let k3 = rotate_key(&db, &secret, &slug, &ext, "rot-key".into(), Some(90))
        .await
        .unwrap();
    let app = app(db.clone(), Some(secret.clone()));
    let ctx_url = format!("/api/v1/projects/{slug}/context");

    // Overlap window: k1, k2, k3 are all valid immediately after rotate, and k2 capped <= 24h
    for k in [&k1, &k2, &k3] {
        assert_eq!(
            http(&app, "GET", &ctx_url, k, "unused", json!({})).await.0,
            200
        );
    }
    let k1_prefix = k1.split('_').nth(2).unwrap();
    let k2_prefix = k2.split('_').nth(2).unwrap();
    let capped: bool = sqlx::query_scalar(
        "SELECT expires_at IS NOT NULL AND expires_at <= NOW() + INTERVAL '24 hours 1 minute'
         FROM api_credentials c JOIN projects p ON p.id=c.project_id
         WHERE p.slug=$1 AND c.key_prefix=$2",
    )
    .bind(&slug)
    .bind(k2_prefix)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(capped);

    // Revoke k1 by its 8-char prefix -> immediately 401, k3 still 200
    revoke_key(&db, &slug, k1_prefix).await.unwrap();
    assert_eq!(
        http(&app, "GET", &ctx_url, &k1, "unused", json!({}))
            .await
            .0,
        401
    );
    assert_eq!(
        http(&app, "GET", &ctx_url, &k3, "unused", json!({}))
            .await
            .0,
        200
    );

    // Per-key write rate limit: burst 5 allowed, 6th returns 429 + Retry-After
    let start_url = format!("/api/v1/projects/{slug}/tasks/start");
    for i in 0..5 {
        let (st, _) = http(
            &app,
            "POST",
            &start_url,
            &k3,
            &format!("rl-req-{i}"),
            json!({
                "feature_key": format!("rl-feat-{i}"),
                "feature_title": format!("RL {i}"),
                "agent_client": "codex",
                "scope": [{"type": "PATH", "path": format!("src/rl/{i}")}]
            }),
        )
        .await;
        assert_eq!(st, 201);
    }
    let req6 = Request::builder()
        .method("POST")
        .uri(&start_url)
        .header("host", "localhost")
        .header("authorization", format!("Bearer {k3}"))
        .header("content-type", "application/json")
        .header("idempotency-key", "rl-req-6")
        .body(axum::body::Body::from(
            json!({
                "feature_key": "rl-feat-6",
                "feature_title": "RL 6",
                "agent_client": "codex",
                "scope": [{"type": "PATH", "path": "src/rl/6"}]
            })
            .to_string(),
        ))
        .unwrap();
    let res6 = app.clone().oneshot(req6).await.unwrap();
    assert_eq!(res6.status(), 429);
    assert!(res6.headers().contains_key("retry-after"));
    // k2 (second key for same member) has an independent write bucket
    let (st_k2, body_k2) = http(
        &app,
        "POST",
        &start_url,
        &k2,
        "rl-k2-write-1",
        json!({
            "feature_key": "rl-feat-k2",
            "feature_title": "RL K2",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/rl/k2"}]
        }),
    )
    .await;
    assert_eq!(st_k2, 429);
    assert_eq!(body_k2["error"]["code"], "ACTIVE_TASK_LIMIT_EXCEEDED");

    // Expired key returns 401
    sqlx::query(
        "UPDATE api_credentials c SET expires_at = NOW() - INTERVAL '1 minute'
         FROM projects p WHERE c.project_id=p.id AND p.slug=$1 AND c.key_prefix=$2",
    )
    .bind(&slug)
    .bind(k2_prefix)
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        http(&app, "GET", &ctx_url, &k2, "unused", json!({}))
            .await
            .0,
        401
    );
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_recovery_reconcile_and_fallback_tc014_tc015() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("rec-{secret}");
    let admin = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("adm-{secret}"),
        "Admin".into(),
        "ADMIN",
    )
    .await
    .unwrap();
    let member_ext = format!("dev-{secret}");
    let member = bootstrap(&db, &secret, &slug, &member_ext, "Dev".into(), "MEMBER")
        .await
        .unwrap();
    let s3 = Arc::new(
        S3Config::new(
            "https://acct.r2.cloudflarestorage.com".into(),
            "huginn-test".into(),
            "auto".into(),
            "AKIAEXAMPLE".into(),
            "secret-key-example".into(),
            86_400,
        )
        .unwrap(),
    );
    let app = app_with_s3(
        db.clone(),
        Some(secret),
        HashSet::new(),
        RateLimiter::with_bursts(100.0, 100.0),
        Some(s3),
    );
    let base = format!("/api/v1/projects/{slug}");

    // TC-014: Live get_context (both REST and MCP) includes project-scoped SigV4 Presigned GET URL
    let (st, ctx_live) = http(
        &app,
        "GET",
        &format!("{base}/context"),
        &member,
        "unused",
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    let fallback_url = ctx_live["fallback"]["context_presigned_url"]
        .as_str()
        .unwrap();
    assert!(fallback_url.contains("/latest/context.json?X-Amz-Algorithm=AWS4-HMAC-SHA256"));
    assert!(ctx_live["fallback"]["expires_at"].is_string());
    let mcp_ctx = tool(&app, &member, "get_context", json!({})).await;
    assert!(
        mcp_ctx["fallback"]["context_presigned_url"]
            .as_str()
            .unwrap()
            .contains("/latest/context.json?X-Amz-Algorithm=AWS4-HMAC-SHA256")
    );
    let old_epoch = ctx_live["server_epoch"].as_str().unwrap().to_owned();

    // TC-015: Entering RECONCILING (project-scoped to keep parallel CI tests isolated) rotates epoch
    let (st, entered) = http(
        &app,
        "POST",
        &format!("{base}/admin/recovery-state"),
        &admin,
        "rec-enter-1",
        json!({"recovery_state": "RECONCILING"}),
    )
    .await;
    assert_eq!(st, 200, "{entered}");
    assert_eq!(entered["recovery_state"], "RECONCILING");
    assert_ne!(entered["server_epoch"].as_str().unwrap(), old_epoch);
    let (st, ctx_rec) = http(
        &app,
        "GET",
        &format!("{base}/context"),
        &member,
        "unused",
        json!({}),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(ctx_rec["recovery_state"], "RECONCILING");
    assert_eq!(ctx_rec["read_only"], true);
    assert_ne!(ctx_rec["server_epoch"].as_str().unwrap(), old_epoch);

    // Normal MEMBER start_task is blocked with 503 PROJECT_RECONCILING
    let (st, err) = http(
        &app,
        "POST",
        &format!("{base}/tasks/start"),
        &member,
        "rec-block-1",
        json!({
            "feature_key": "blocked-feat",
            "feature_title": "Blocked",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/auth"}]
        }),
    )
    .await;
    assert_eq!(st, 503);
    assert_eq!(err["error"]["code"], "PROJECT_RECONCILING");

    // Non-ADMIN calling /admin/reconcile-task is rejected with 403
    let (st, _) = http(
        &app,
        "POST",
        &format!("{base}/admin/reconcile-task"),
        &member,
        "rec-unauth-1",
        json!({
            "member_external_key": member_ext,
            "feature_key": "lost-feat",
            "feature_title": "Lost Task",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/auth"}]
        }),
    )
    .await;
    assert_eq!(st, 403);

    // ADMIN reconciles the lost task from local receipt -> 201 Created
    let (st, rec_task) = http(
        &app,
        "POST",
        &format!("{base}/admin/reconcile-task"),
        &admin,
        "rec-adm-1",
        json!({
            "member_external_key": member_ext,
            "feature_key": "lost-feat",
            "feature_title": "Lost Task",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/auth"}],
            "receipt_note": "reconciled from ~/.tcrs/receipts"
        }),
    )
    .await;
    assert_eq!(st, 201, "{rec_task}");
    assert_eq!(rec_task["task_id"], "TASK-0001");

    // ADMIN transitions recovery_state back to NORMAL
    let (st, norm) = http(
        &app,
        "POST",
        &format!("{base}/admin/recovery-state"),
        &admin,
        "rec-adm-2",
        json!({"recovery_state": "NORMAL"}),
    )
    .await;
    assert_eq!(st, 200, "{norm}");
    assert_eq!(norm["recovery_state"], "NORMAL");

    // After NORMAL, overlapping scope is properly blocked with 409 SCOPE_OVERLAP (split-brain prevented!)
    let (st, overlap_err) = http(
        &app,
        "POST",
        &format!("{base}/tasks/start"),
        &admin,
        "rec-post-1",
        json!({
            "feature_key": "dup-feat",
            "feature_title": "Dup",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/auth/service.rs"}]
        }),
    )
    .await;
    assert_eq!(st, 409, "{overlap_err}");
    assert_eq!(overlap_err["error"]["code"], "SCOPE_OVERLAP");

    // CLI helper recovery_complete succeeds & records RECOVERY_STATE_CHANGED system audit event
    recovery_complete(&db, &slug).await.unwrap();
    let rec_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_events WHERE project_id=(SELECT id FROM projects WHERE slug=$1)
         AND event_type='RECOVERY_STATE_CHANGED'",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    assert!(rec_events >= 3);

    // Replaying an admin idempotency key after a subsequent epoch rotation returns 409 SERVER_EPOCH_MISMATCH
    let (st, _) = http(
        &app,
        "POST",
        &format!("{base}/admin/recovery-state"),
        &admin,
        "rec-enter-2",
        json!({"recovery_state": "RECONCILING"}),
    )
    .await;
    assert_eq!(st, 200);
    let (st, stale_replay) = http(
        &app,
        "POST",
        &format!("{base}/admin/reconcile-task"),
        &admin,
        "rec-adm-1",
        json!({
            "member_external_key": member_ext,
            "feature_key": "lost-feat",
            "feature_title": "Lost Task",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/auth"}],
            "receipt_note": "reconciled from ~/.tcrs/receipts"
        }),
    )
    .await;
    assert_eq!(st, 409, "{stale_replay}");
    assert_eq!(stale_replay["error"]["code"], "SERVER_EPOCH_MISMATCH");
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_heterogeneous_mcp_rest_interop_tc017() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let secret = Uuid::new_v4().to_string();
    let slug = format!("interop-{secret}");
    let claude_key = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("claude-{secret}"),
        "Alice (Claude)".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    let codex_key = bootstrap(
        &db,
        &secret,
        &slug,
        &format!("codex-{secret}"),
        "Bob (Codex)".into(),
        "MEMBER",
    )
    .await
    .unwrap();
    let app = app_with_limiter(
        db.clone(),
        Some(secret),
        HashSet::new(),
        RateLimiter::with_bursts(100.0, 100.0),
    );
    let base = format!("/api/v1/projects/{slug}");

    // AC-INTEROP-01: Claude Code & Codex CLI race concurrently over /mcp on overlapping paths
    let (res_claude, res_codex) = tokio::join!(
        tool(
            &app,
            &claude_key,
            "start_task",
            json!({
                "idempotency_key": "interop-race-claude-1",
                "feature_key": "auth-login",
                "feature_title": "Claude Login API",
                "agent_client": "claude-code",
                "agent_model": "claude-sonnet",
                "scope": [{"type": "PATH", "path": "backend/auth"}]
            })
        ),
        tool(
            &app,
            &codex_key,
            "start_task",
            json!({
                "idempotency_key": "interop-race-codex-1",
                "feature_key": "auth-service",
                "feature_title": "Codex Auth Service",
                "agent_client": "codex-cli",
                "agent_model": "gpt-6.3-astra",
                "scope": [{"type": "PATH", "path": "backend/auth/service.rs"}]
            })
        )
    );
    let claude_won = res_claude["status"] == "IN_PROGRESS";
    let codex_won = res_codex["status"] == "IN_PROGRESS";
    assert_ne!(
        claude_won, codex_won,
        "exactly one CLI must win: claude={res_claude}, codex={res_codex}"
    );
    let (winner_key, loser_key, winner_res, winner_idem, winner_payload) = if claude_won {
        assert_eq!(res_codex["error"]["code"], "SCOPE_OVERLAP");
        (
            &claude_key,
            &codex_key,
            res_claude,
            "interop-race-claude-1",
            json!({
                "feature_key": "auth-login",
                "feature_title": "Claude Login API",
                "agent_client": "claude-code",
                "agent_model": "claude-sonnet",
                "scope": [{"type": "PATH", "path": "backend/auth"}]
            }),
        )
    } else {
        assert_eq!(res_claude["error"]["code"], "SCOPE_OVERLAP");
        (
            &codex_key,
            &claude_key,
            res_codex,
            "interop-race-codex-1",
            json!({
                "feature_key": "auth-service",
                "feature_title": "Codex Auth Service",
                "agent_client": "codex-cli",
                "agent_model": "gpt-6.3-astra",
                "scope": [{"type": "PATH", "path": "backend/auth/service.rs"}]
            }),
        )
    };

    // AC-INTEROP-02 & AC-INTEROP-06: Replaying the MCP start_task over REST returns the exact same receipt
    let (rest_st, rest_replay) = http(
        &app,
        "POST",
        &format!("{base}/tasks/start"),
        winner_key,
        winner_idem,
        winner_payload,
    )
    .await;
    assert_eq!(rest_st, 201);
    assert_eq!(rest_replay, winner_res);

    // AC-INTEROP-03: Loser CLI sees winner's active task via get_context, and sees it in completed_tasks after finish
    let ctx = tool(&app, loser_key, "get_context", json!({})).await;
    assert_eq!(ctx["active_tasks"].as_array().unwrap().len(), 1);
    let task_id = winner_res["task_id"].as_str().unwrap();
    assert_eq!(ctx["active_tasks"][0]["task_id"], task_id);
    let epoch = winner_res["server_epoch"].as_str().unwrap();

    // Complete with SELF_REPORTED (no commit_hash), verify pr_merged == false
    let completed = tool(
        &app,
        winner_key,
        "complete_task",
        json!({
            "idempotency_key": "interop-complete-1",
            "task_id": task_id,
            "expected_version": 1,
            "server_epoch": epoch,
            "summary": "Implemented auth module"
        }),
    )
    .await;
    assert_eq!(completed["status"], "COMPLETED");
    assert_eq!(completed["verification_level"], "SELF_REPORTED");
    assert_eq!(completed["pr_merged"], false);
    let after_complete = tool(&app, loser_key, "get_context", json!({})).await;
    assert_eq!(after_complete["active_tasks"], json!([]));
    assert_eq!(after_complete["completed_tasks"][0]["task_id"], task_id);

    // AC-INTEROP-04 & AC-INTEROP-06: Transition loser's task to STALE (scoped to this project only,
    // without touching other parallel CI tests) and verify MCP & REST both reject overlapping scope identically
    let next_task = tool(
        &app,
        loser_key,
        "start_task",
        json!({
            "idempotency_key": "interop-next-1",
            "feature_key": "auth-followup",
            "feature_title": "Followup",
            "agent_client": "codex-cli",
            "scope": [{"type": "PATH", "path": "backend/auth/service.rs"}]
        }),
    )
    .await;
    assert_eq!(next_task["status"], "IN_PROGRESS");
    let next_id = next_task["task_id"].as_str().unwrap();
    sqlx::query(
        "UPDATE tasks SET status='STALE', version=version+1
         WHERE project_id=(SELECT id FROM projects WHERE slug=$1) AND display_id=$2",
    )
    .bind(&slug)
    .bind(next_id)
    .execute(&db)
    .await
    .unwrap();
    let stale_detail = tool(&app, loser_key, "get_task", json!({"task_id": next_id})).await;
    assert_eq!(stale_detail["status"], "STALE");

    let blocked_mcp = tool(
        &app,
        winner_key,
        "start_task",
        json!({
            "idempotency_key": "interop-stale-block-1",
            "feature_key": "auth-conflict",
            "feature_title": "Should Block",
            "agent_client": "claude-code",
            "scope": [{"type": "PATH", "path": "backend/auth"}]
        }),
    )
    .await;
    let (rest_block_st, blocked_rest) = http(
        &app,
        "POST",
        &format!("{base}/tasks/start"),
        winner_key,
        "interop-stale-block-2",
        json!({
            "feature_key": "auth-conflict",
            "feature_title": "Should Block",
            "agent_client": "claude-code",
            "scope": [{"type": "PATH", "path": "backend/auth"}]
        }),
    )
    .await;
    assert_eq!(rest_block_st, 409);
    assert_eq!(blocked_mcp["error"]["code"], "SCOPE_OVERLAP");
    assert_eq!(blocked_rest["error"]["code"], "SCOPE_OVERLAP");
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_github_oauth_flow() {
    use axum::body::{Body, to_bytes};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let slug = format!("oauth-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let secret = "0123456789abcdef0123456789abcdef".to_owned();

    // Mock GitHub OAuth + REST API server
    let gh_app = Router::new()
        .route(
            "/login/oauth/access_token",
            post(|body: String| async move {
                let pairs: HashMap<String, String> = url::form_urlencoded::parse(body.as_bytes())
                    .map(|(k, v)| (k.into_owned(), v.into_owned()))
                    .collect();
                let tok = match pairs.get("code").map(String::as_str) {
                    Some("gh-code-allowed") => "gho_allowed",
                    Some("gh-code-denied") => "gho_denied",
                    _ => "",
                };
                Json(json!({ "access_token": tok }))
            }),
        )
        .route(
            "/user",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer gho_allowed" {
                    (
                        StatusCode::OK,
                        Json(json!({ "id": 4242, "login": "teammate-gh", "name": "Team Mate" })),
                    )
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({ "id": 9999, "login": "outsider-gh", "name": "Outsider" })),
                    )
                }
            }),
        )
        .route(
            "/repos/org/private-repo",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if auth == "Bearer gho_allowed" {
                    (
                        StatusCode::OK,
                        Json(json!({ "permissions": { "push": true, "pull": true } })),
                    )
                } else {
                    // Simulate public repo returning 200 OK without push permission -> must still be denied!
                    (
                        StatusCode::OK,
                        Json(json!({ "permissions": { "push": false, "pull": true } })),
                    )
                }
            }),
        );
    let gh_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gh_addr = gh_listener.local_addr().unwrap();
    let gh_srv = tokio::spawn(async move {
        let _ = axum::serve(gh_listener, gh_app).await;
    });

    let cfg = Arc::new(OAuthConfig {
        public_base_url: "https://huginn.test".into(),
        github_client_id: "gh_cid".into(),
        github_client_secret: "gh_csec".into(),
        default_project: slug.clone(),
        allowed_repo: Some("org/private-repo".into()),
        allowed_users: HashSet::new(),
        github_oauth_base: format!("http://{gh_addr}"),
        github_api_base: format!("http://{gh_addr}"),
        token_ttl_days: 30,
    });
    let app = app_with_oauth(
        db,
        Some(secret),
        HashSet::new(),
        RateLimiter::new(),
        None,
        Some(cfg),
        None,
        None,
    );

    // 1. Unauthenticated /mcp returns 401 with WWW-Authenticate resource_metadata
    let res_401 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/mcp")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_401.status(), StatusCode::UNAUTHORIZED);
    let www = res_401
        .headers()
        .get("www-authenticate")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(www.contains("https://huginn.test/.well-known/oauth-protected-resource"));

    // 2. Metadata discovery endpoints
    let res_prm = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/.well-known/oauth-protected-resource")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_prm.status(), StatusCode::OK);

    // 3. Dynamic Client Registration (RFC 7591)
    let res_reg = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/register")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "client_name": "test-cli",
                        "redirect_uris": ["http://127.0.0.1:9999/cb"]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_reg.status(), StatusCode::CREATED);
    let reg_json: Value =
        serde_json::from_slice(&to_bytes(res_reg.into_body(), 16384).await.unwrap()).unwrap();
    let client_id = reg_json["client_id"].as_str().unwrap().to_owned();

    // Helper to initiate /oauth/authorize and extract GitHub state
    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk-extra";
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let auth_uri = format!(
        "/oauth/authorize?client_id={client_id}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&response_type=code&code_challenge={challenge}&code_challenge_method=S256&state=cli-state-1"
    );

    // 4a. Wrong resource parameter is rejected
    let bad_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "{auth_uri}&resource=https%3A%2F%2Fevil.example%2Fmcp"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_res.status(), StatusCode::BAD_REQUEST);

    // 4b. Consent page -> confirm -> Unauthorized GitHub user (even with public-repo 200 OK & push=false) is blocked with 403
    let r1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&auth_uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let cookie1 = r1
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let st1 = cookie1.split_once('=').unwrap().1.to_owned();
    let c1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize/confirm")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("cookie", &cookie1)
                .body(Body::from(format!("state={st1}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(c1.status(), StatusCode::SEE_OTHER);
    // Missing browser cookie -> 403 CSRF protection
    let cb_no_cookie = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/oauth/github/callback?code=gh-code-allowed&state={st1}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_no_cookie.status(), StatusCode::FORBIDDEN);
    // With cookie but push=false -> 403
    let cb_denied = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/oauth/github/callback?code=gh-code-denied&state={st1}"
                ))
                .header("cookie", &cookie1)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_denied.status(), StatusCode::FORBIDDEN);

    // 5. Authorized GitHub collaborator -> consent -> confirm -> concurrent PKCE exchange -> live API access
    let r2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(&auth_uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let cookie2 = r2
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let st2 = cookie2.split_once('=').unwrap().1.to_owned();
    let c2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize/confirm")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("cookie", &cookie2)
                .body(Body::from(format!("state={st2}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(c2.status(), StatusCode::SEE_OTHER);
    let cb_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/oauth/github/callback?code=gh-code-allowed&state={st2}"
                ))
                .header("cookie", &cookie2)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cb_ok.status(), StatusCode::TEMPORARY_REDIRECT);
    let cli_cb =
        url::Url::parse(cb_ok.headers().get("location").unwrap().to_str().unwrap()).unwrap();
    let huginn_code = cli_cb
        .query_pairs()
        .find(|(k, _)| k == "code")
        .unwrap()
        .1
        .into_owned();
    assert_eq!(
        cli_cb.query_pairs().find(|(k, _)| k == "state").unwrap().1,
        "cli-state-1"
    );

    // Wrong resource on /oauth/token rejected
    let bad_tok_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=authorization_code&code={huginn_code}&code_verifier={verifier}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&client_id={client_id}&resource=https%3A%2F%2Fevil.example%2Fmcp"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_tok_res.status(), StatusCode::BAD_REQUEST);

    // Wrong PKCE verifier rejected
    let bad_tok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=authorization_code&code={huginn_code}&code_verifier=wrong-verifier-00000000000000000000000000000&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&client_id={client_id}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_tok.status(), StatusCode::BAD_REQUEST);

    // Concurrent PKCE token exchange: exactly ONE succeeds (200), the other fails (400)
    let form_body = format!(
        "grant_type=authorization_code&code={huginn_code}&code_verifier={verifier}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&client_id={client_id}"
    );
    let (tok_a, tok_b) = tokio::join!(
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form_body.clone()))
                .unwrap(),
        ),
        app.clone().oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form_body))
                .unwrap(),
        ),
    );
    let (ra, rb) = (tok_a.unwrap(), tok_b.unwrap());
    let (ok_tok, err_tok) = if ra.status() == StatusCode::OK {
        (ra, rb)
    } else {
        (rb, ra)
    };
    assert_eq!(ok_tok.status(), StatusCode::OK);
    assert_eq!(err_tok.status(), StatusCode::BAD_REQUEST);
    let tok_json: Value =
        serde_json::from_slice(&to_bytes(ok_tok.into_body(), 16384).await.unwrap()).unwrap();
    let bearer = tok_json["access_token"].as_str().unwrap();
    assert!(bearer.starts_with("tcrs_live_"));

    // Replay of same authorization code is rejected
    let replay_tok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=authorization_code&code={huginn_code}&code_verifier={verifier}&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcb&client_id={client_id}"
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(replay_tok.status(), StatusCode::BAD_REQUEST);

    // Newly provisioned OAuth token works immediately on project context endpoint
    let (ctx_st, ctx_body) = http(
        &app,
        "GET",
        &format!("/api/v1/projects/{slug}/context"),
        bearer,
        "unused",
        json!({}),
    )
    .await;
    assert_eq!(ctx_st, 200, "{ctx_body}");
    assert_eq!(ctx_body["project_slug"], slug);

    // 6. Self-service /oauth/connect flow (for Antigravity / header-based MCP clients)
    let wc_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/oauth/connect")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wc_res.status(), StatusCode::OK);
    let wc_cookie = wc_res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let wc_state = wc_cookie.split_once('=').unwrap().1.to_owned();
    let wc_confirm = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/oauth/authorize/confirm")
                .header("content-type", "application/x-www-form-urlencoded")
                .header("cookie", &wc_cookie)
                .body(Body::from(format!("state={wc_state}")))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wc_confirm.status(), StatusCode::SEE_OTHER);
    let wc_cb = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/oauth/github/callback?code=gh-code-allowed&state={wc_state}"
                ))
                .header("cookie", &wc_cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wc_cb.status(), StatusCode::OK);
    assert_eq!(
        wc_cb
            .headers()
            .get("cache-control")
            .unwrap()
            .to_str()
            .unwrap(),
        "no-store"
    );
    let wc_html =
        String::from_utf8(to_bytes(wc_cb.into_body(), 32768).await.unwrap().to_vec()).unwrap();
    assert!(wc_html.contains("tcrs_live_"));

    gh_srv.abort();
}

#[test]
fn extra_instructions_appended_when_non_empty() {
    assert_eq!(build_instructions(None).as_ref(), BASE_INSTRUCTIONS);
    assert_eq!(
        build_instructions(Some("   \n ")).as_ref(),
        BASE_INSTRUCTIONS
    );
    let combined = build_instructions(Some("  Sync team docs on complete.  "));
    assert_eq!(
        combined.as_ref(),
        format!("{BASE_INSTRUCTIONS}\n\nSync team docs on complete.")
    );
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_github_pr_merge_webhook() {
    use axum::body::{Body, to_bytes};
    use hmac::{Hmac, KeyInit, Mac};
    use sha2::Sha256;

    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let slug = format!("wh-{}", Uuid::new_v4().simple());
    let pepper = "0123456789abcdef0123456789abcdef";
    let wh_secret = "fedcba9876543210fedcba9876543210";
    let key = bootstrap(&db, pepper, &slug, "alice", "Alice".into(), "ADMIN")
        .await
        .unwrap();
    let bob = bootstrap(&db, pepper, &slug, "bob", "Bob".into(), "MEMBER")
        .await
        .unwrap();
    let wh_cfg = Arc::new(WebhookConfig {
        secret: Arc::from(wh_secret),
        project: slug.clone(),
        allowed_repo: Some("Cov4w/jobscord".into()),
    });
    let app = app_with_oauth(
        db.clone(),
        Some(pepper.into()),
        HashSet::new(),
        RateLimiter::new(),
        None,
        None,
        Some(wh_cfg),
        None,
    );

    let sign = |body: &[u8]| -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(wh_secret.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    };

    // Start two tasks on different branches
    let (st1, r1) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/start"),
        &key,
        "wh-start-1",
        json!({
            "feature_key": "auth-login",
            "feature_title": "로그인 구현",
            "agent_client": "codex",
            "git_branch": "feat/auth-login",
            "scope": [{"type": "PATH", "path": "src/auth"}]
        }),
    )
    .await;
    assert_eq!(st1, 201, "{r1}");
    let task1_id = r1["task_id"].as_str().unwrap().to_owned();

    let (st2, r2) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/start"),
        &bob,
        "wh-start-2",
        json!({
            "feature_key": "ui-home",
            "feature_title": "홈 화면",
            "agent_client": "claude",
            "git_branch": "feat/ui-home",
            "scope": [{"type": "PATH", "path": "src/ui"}]
        }),
    )
    .await;
    assert_eq!(st2, 201, "{r2}");

    // 1. Invalid signature -> 401
    let body_bad = br#"{"action":"closed"}"#;
    let res_401 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", "sha256=0000")
                .body(Body::from(body_bad.as_slice()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_401.status(), StatusCode::UNAUTHORIZED);

    // 2. Oversized body (> 256 KiB) -> 413
    let huge = vec![b'a'; 256 * 1024 + 1];
    let res_413 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", "sha256=0000")
                .body(Body::from(huge))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_413.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 3. Wrong repository -> 403
    let wrong_repo = serde_json::to_vec(&json!({
        "action": "closed",
        "repository": {"id": 999, "full_name": "evil/repo"},
        "pull_request": {
            "number": 9,
            "merged": true,
            "title": "hijack",
            "head": {"ref": "feat/auth-login", "repo": {"id": 999}},
            "merge_commit_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }
    }))
    .unwrap();
    let res_403 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&wrong_repo))
                .body(Body::from(wrong_repo))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_403.status(), StatusCode::FORBIDDEN);

    // 4. Fork PR with same branch name -> ignored
    let fork_payload = serde_json::to_vec(&json!({
        "action": "closed",
        "repository": {"id": 100, "full_name": "cov4w/jobscord"},
        "pull_request": {
            "number": 11,
            "merged": true,
            "title": "fork pr",
            "head": {"ref": "feat/auth-login", "repo": {"id": 200}},
            "merge_commit_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        }
    }))
    .unwrap();
    let res_fork = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&fork_payload))
                .body(Body::from(fork_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_fork.status(), StatusCode::OK);
    let fork_json: Value =
        serde_json::from_slice(&to_bytes(res_fork.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(fork_json["reason"], json!("fork_pr"));

    // 5a. Missing merged_at on merged PR -> 400 INVALID_INPUT
    let missing_ts = serde_json::to_vec(&json!({
        "action": "closed",
        "repository": {"id": 100, "full_name": "cov4w/jobscord"},
        "pull_request": {
            "number": 10,
            "merged": true,
            "title": "missing merged_at",
            "head": {"ref": "feat/auth-login", "repo": {"id": 100}},
            "merge_commit_sha": "cccccccccccccccccccccccccccccccccccccccc"
        }
    }))
    .unwrap();
    let res_400 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&missing_ts))
                .body(Body::from(missing_ts))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_400.status(), StatusCode::BAD_REQUEST);

    // 5b. CHECK constraint rejects NULL-actor TASK_COMPLETED without source='github_pr_merge'
    let bad_evt = sqlx::query(
        "INSERT INTO task_events(project_id,task_id,actor_member_id,event_type,context_version,payload)
         SELECT project_id,id,NULL,'TASK_COMPLETED',999,'{}'::jsonb
         FROM tasks WHERE display_id=$1 AND project_id=(SELECT id FROM projects WHERE slug=$2)",
    )
    .bind(&task1_id)
    .bind(&slug)
    .execute(&db)
    .await;
    assert!(bad_evt.is_err());

    // 5c. Stale/replayed merged_at before task started_at -> does NOT complete newer task
    let old_merge = serde_json::to_vec(&json!({
        "action": "closed",
        "repository": {"id": 100, "full_name": "cov4w/jobscord"},
        "pull_request": {
            "number": 10,
            "merged": true,
            "title": "old pr on reused branch",
            "merged_at": "2020-01-01T00:00:00Z",
            "head": {"ref": "feat/auth-login", "repo": {"id": 100}},
            "merge_commit_sha": "cccccccccccccccccccccccccccccccccccccccc"
        }
    }))
    .unwrap();
    let res_old = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&old_merge))
                .body(Body::from(old_merge))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_old.status(), StatusCode::OK);
    let old_json: Value =
        serde_json::from_slice(&to_bytes(res_old.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(old_json["completed_tasks"], json!([]));

    // 6. Valid merged PR -> auto-completes feat/auth-login, writes audit event, increments context_version
    let before_ver: i64 = sqlx::query_scalar("SELECT context_version FROM projects WHERE slug=$1")
        .bind(&slug)
        .fetch_one(&db)
        .await
        .unwrap();
    let merge_payload = serde_json::to_vec(&json!({
        "action": "closed",
        "repository": {"id": 100, "full_name": "cov4w/jobscord"},
        "pull_request": {
            "number": 12,
            "merged": true,
            "title": "feat: 로그인 API 구현",
            "merged_at": "2099-01-01T00:00:00Z",
            "head": {"ref": "feat/auth-login", "repo": {"id": 100}},
            "merge_commit_sha": "abcdef0123456789abcdef0123456789abcdef01"
        }
    }))
    .unwrap();
    let res_ok = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&merge_payload))
                .body(Body::from(merge_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_ok.status(), StatusCode::OK);
    let ok_json: Value =
        serde_json::from_slice(&to_bytes(res_ok.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(ok_json["completed_tasks"], json!([task1_id]));

    let after_ver: i64 = sqlx::query_scalar("SELECT context_version FROM projects WHERE slug=$1")
        .bind(&slug)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(after_ver, before_ver + 1);
    let evt_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_events te JOIN projects p ON p.id=te.project_id
         WHERE p.slug=$1 AND te.event_type='TASK_COMPLETED'
           AND te.actor_member_id IS NULL AND te.payload->>'source'='github_pr_merge'",
    )
    .bind(&slug)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(evt_count, 1);

    // Duplicate delivery is idempotent (0 completed)
    let res_dup = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&merge_payload))
                .body(Body::from(merge_payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_dup.status(), StatusCode::OK);
    let dup_json: Value =
        serde_json::from_slice(&to_bytes(res_dup.into_body(), 16384).await.unwrap()).unwrap();
    assert_eq!(dup_json["completed_tasks"], json!([]));

    // 7. Reconciling project -> 503 PROJECT_RECONCILING
    sqlx::query("UPDATE projects SET recovery_state='RECONCILING' WHERE slug=$1")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();
    let res_503 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header("x-hub-signature-256", sign(&merge_payload))
                .body(Body::from(merge_payload))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_503.status(), StatusCode::SERVICE_UNAVAILABLE);
    sqlx::query("UPDATE projects SET recovery_state='NORMAL' WHERE slug=$1")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();

    // 8. Bob can now reserve src/auth without 409 CONFLICT, while feat/ui-home stays IN_PROGRESS
    let (st3, r3) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/start"),
        &bob,
        "wh-start-3",
        json!({
            "feature_key": "auth-refresh",
            "feature_title": "토큰 갱신",
            "agent_client": "claude",
            "git_branch": "feat/auth-refresh",
            "scope": [{"type": "PATH", "path": "src/auth"}]
        }),
    )
    .await;
    assert_eq!(st3, 201, "{r3}");
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_team_notes_lifecycle() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let slug = format!("notes-{}", Uuid::new_v4().simple());
    let other_slug = format!("notes-other-{}", Uuid::new_v4().simple());
    let pepper = "0123456789abcdef0123456789abcdef";

    let admin_key = bootstrap(&db, pepper, &slug, "admin1", "Admin".into(), "ADMIN")
        .await
        .unwrap();
    let bob_key = bootstrap(&db, pepper, &slug, "bob1", "Bob".into(), "MEMBER")
        .await
        .unwrap();
    let carol_key = bootstrap(&db, pepper, &slug, "carol1", "Carol".into(), "MEMBER")
        .await
        .unwrap();
    let ro_key = bootstrap(&db, pepper, &slug, "ro1", "Viewer".into(), "READONLY")
        .await
        .unwrap();
    let _outsider = bootstrap(
        &db,
        pepper,
        &other_slug,
        "out1",
        "Outsider".into(),
        "MEMBER",
    )
    .await
    .unwrap();

    let bob_id: Uuid = sqlx::query_scalar("SELECT id FROM members WHERE external_key='bob1'")
        .fetch_one(&db)
        .await
        .unwrap();
    let ro_id: Uuid = sqlx::query_scalar("SELECT id FROM members WHERE external_key='ro1'")
        .fetch_one(&db)
        .await
        .unwrap();
    let outsider_id: Uuid = sqlx::query_scalar("SELECT id FROM members WHERE external_key='out1'")
        .fetch_one(&db)
        .await
        .unwrap();

    let app = app_with_limiter(
        db.clone(),
        Some(pepper.into()),
        HashSet::new(),
        RateLimiter::with_bursts(100.0, 100.0),
    );

    // 1. READONLY cannot post_note (403)
    let (st, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &ro_key,
        "note-ro-1",
        json!({"kind": "SHARE", "title": "hi", "body": "blocked"}),
    )
    .await;
    assert_eq!(st, 403);

    // 2. Invalid target UUID -> 400; READONLY or outsider target -> 404
    let (st, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &admin_key,
        "note-bad-uuid",
        json!({"kind": "REQUEST", "title": "t", "body": "b", "target_member_id": "not-a-uuid"}),
    )
    .await;
    assert_eq!(st, 400);

    for (k, tid) in [("note-ro-target", ro_id), ("note-out-target", outsider_id)] {
        let (st, r) = http(
            &app,
            "POST",
            &format!("/api/v1/projects/{slug}/notes"),
            &admin_key,
            k,
            json!({"kind": "REQUEST", "title": "t", "body": "b", "target_member_id": tid}),
        )
        .await;
        assert_eq!(st, 404, "{r}");
    }

    // 3. Post broadcast NOTICE (by MEMBER Carol) + directed REQUEST (Admin -> Bob)
    let notice = tool(
        &app,
        &carol_key,
        "post_note",
        json!({
            "idempotency_key": "note-notice-1",
            "kind": "NOTICE",
            "title": "배포 공지",
            "body": "오늘 저녁 v2.1 배포 예정입니다."
        }),
    )
    .await;
    let notice_id = notice["note_id"].as_str().unwrap().to_owned();
    assert_eq!(notice["_trust_boundary"], tcrs_core::TRUST);

    // Idempotent replay returns same note_id; conflicting payload returns 422
    let (st_rep, r_rep) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &carol_key,
        "note-notice-1",
        json!({"kind": "NOTICE", "title": "배포 공지", "body": "오늘 저녁 v2.1 배포 예정입니다."}),
    )
    .await;
    assert_eq!(st_rep, 201);
    assert_eq!(r_rep["note_id"], notice_id);

    let (st_422, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &carol_key,
        "note-notice-1",
        json!({"kind": "NOTICE", "title": "다른 제목", "body": "conflict"}),
    )
    .await;
    assert_eq!(st_422, 422);

    let (st_req, req_note) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &admin_key,
        "note-req-bob-1",
        json!({
            "kind": "REQUEST",
            "title": "ERD 확인 요청",
            "body": "documents 테이블 스키마 확인 부탁드립니다.",
            "target_member_id": bob_id
        }),
    )
    .await;
    assert_eq!(st_req, 201, "{req_note}");
    let req_id = req_note["note_id"].as_str().unwrap().to_owned();

    // 4. get_context open_notes_count matches default list_notes (Bob=2, Carol=1, Admin=1)
    let bob_ctx = tool(&app, &bob_key, "get_context", json!({})).await;
    assert_eq!(bob_ctx["open_notes_count"], 2);
    let bob_list = tool(&app, &bob_key, "list_notes", json!({})).await;
    assert_eq!(bob_list["count"], 2);
    assert_eq!(bob_list["notes"].as_array().unwrap().len(), 2);
    assert_eq!(bob_list["_trust_boundary"], tcrs_core::TRUST);

    let admin_ctx = tool(&app, &admin_key, "get_context", json!({})).await;
    assert_eq!(admin_ctx["open_notes_count"], 1); // only broadcast; sent note not counted
    let admin_sent = tool(
        &app,
        &admin_key,
        "list_notes",
        json!({"include_sent": true}),
    )
    .await;
    assert_eq!(admin_sent["notes"].as_array().unwrap().len(), 2);

    // 5. Cursor pagination (limit=1)
    let page1 = tool(&app, &bob_key, "list_notes", json!({"limit": 1})).await;
    assert_eq!(page1["has_more"], true);
    let cur = page1["next_cursor"].as_str().unwrap();
    let page2 = tool(
        &app,
        &bob_key,
        "list_notes",
        json!({"limit": 1, "cursor": cur}),
    )
    .await;
    assert_eq!(page2["notes"].as_array().unwrap().len(), 1);
    assert_ne!(page1["notes"][0]["note_id"], page2["notes"][0]["note_id"]);

    // 6. Ack permissions:
    // - Bob cannot ack Carol's broadcast notice (403)
    let (st_forbid, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{notice_id}/ack"),
        &bob_key,
        "ack-bob-notice",
        json!({}),
    )
    .await;
    assert_eq!(st_forbid, 403);

    // - REST path/body note_id mismatch -> 400
    let (st_mis, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{req_id}/ack"),
        &bob_key,
        "ack-mismatch",
        json!({"note_id": notice_id}),
    )
    .await;
    assert_eq!(st_mis, 400);

    // - Carol cannot ack Admin->Bob directed request (403)
    let (st_c_forbid, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{req_id}/ack"),
        &carol_key,
        "ack-carol-bobreq",
        json!({}),
    )
    .await;
    assert_eq!(st_c_forbid, 403);

    // - Bob acks directed request -> 200 (response does NOT echo title/body)
    let (st_ack, ack_res) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{req_id}/ack"),
        &bob_key,
        "ack-bob-req-1",
        json!({}),
    )
    .await;
    assert_eq!(st_ack, 200, "{ack_res}");
    assert_eq!(ack_res["note_id"], req_id);
    assert!(ack_res.get("body").is_none());

    // - Idempotent replay of ack_note returns 200 with same acked_at
    let (st_ack_rep, ack_rep) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{req_id}/ack"),
        &bob_key,
        "ack-bob-req-1",
        json!({}),
    )
    .await;
    assert_eq!(st_ack_rep, 200);
    assert_eq!(ack_rep["acked_at"], ack_res["acked_at"]);

    // - Unauthorized Carol still gets 403 (not 409) on already-acked note
    let (st_c_after, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{req_id}/ack"),
        &carol_key,
        "ack-carol-after",
        json!({}),
    )
    .await;
    assert_eq!(st_c_after, 403);

    // - Second ack with new key -> 409 NOTE_ALREADY_ACKED
    let (st_dup, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{req_id}/ack"),
        &bob_key,
        "ack-bob-req-2",
        json!({}),
    )
    .await;
    assert_eq!(st_dup, 409);

    // - Admin can close Carol's broadcast notice -> 200
    let (st_adm, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{notice_id}/ack"),
        &admin_key,
        "ack-admin-notice",
        json!({}),
    )
    .await;
    assert_eq!(st_adm, 200);

    // 7. Expired note -> 409 NOTE_EXPIRED
    let (st_exp_post, exp_note) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &bob_key,
        "note-exp-1",
        json!({"kind": "SHARE", "title": "expiring", "body": "soon", "ttl_hours": 1}),
    )
    .await;
    assert_eq!(st_exp_post, 201);
    let exp_id = Uuid::parse_str(exp_note["note_id"].as_str().unwrap()).unwrap();
    sqlx::query("UPDATE team_notes SET created_at = NOW() - interval '2 hours', expires_at = NOW() - interval '1 hour' WHERE id = $1")
        .bind(exp_id)
        .execute(&db)
        .await
        .unwrap();
    let (st_exp_ack, exp_err) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{exp_id}/ack"),
        &bob_key,
        "ack-exp-1",
        json!({}),
    )
    .await;
    assert_eq!(st_exp_ack, 409, "{exp_err}");
    assert_eq!(exp_err["error"]["code"], "NOTE_EXPIRED");

    // 8. Per-author 20 open note limit -> 21st returns 409 NOTE_LIMIT_EXCEEDED
    for i in 0..20 {
        let (st_i, r_i) = http(
            &app,
            "POST",
            &format!("/api/v1/projects/{slug}/notes"),
            &carol_key,
            &format!("note-cap-{i:02}"),
            json!({"kind": "SHARE", "title": format!("s{i}"), "body": "ok"}),
        )
        .await;
        assert_eq!(st_i, 201, "{r_i}");
    }
    let (st_21, r_21) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &carol_key,
        "note-cap-20",
        json!({"kind": "SHARE", "title": "overflow", "body": "no"}),
    )
    .await;
    assert_eq!(st_21, 409, "{r_21}");
    assert_eq!(r_21["error"]["code"], "NOTE_LIMIT_EXCEEDED");

    // 9. RECONCILING blocks post_note with 503
    sqlx::query("UPDATE projects SET recovery_state='RECONCILING' WHERE slug=$1")
        .bind(&slug)
        .execute(&db)
        .await
        .unwrap();
    let (st_503, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &bob_key,
        "note-rec-1",
        json!({"kind": "SHARE", "title": "t", "body": "b"}),
    )
    .await;
    assert_eq!(st_503, 503);
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_admin_stats() {
    let db = PgPool::connect(&std::env::var("DATABASE_URL").unwrap())
        .await
        .unwrap();
    MIGRATIONS.run(&db).await.unwrap();
    let slug = format!("stats-{}", Uuid::new_v4().simple());
    let pepper = "0123456789abcdef0123456789abcdef";

    // Two members with the same display_name to verify grouping by member_id
    let m1_key = bootstrap(&db, pepper, &slug, "s-m1", "SameName".into(), "ADMIN")
        .await
        .unwrap();
    let m2_key = bootstrap(&db, pepper, &slug, "s-m2", "SameName".into(), "MEMBER")
        .await
        .unwrap();

    // 1. Empty project: counts are 0, rates/durations are None, no divide-by-zero
    let empty = context_server::stats::project_stats(&db, &slug, None)
        .await
        .unwrap();
    assert_eq!(empty.tasks.total, 0);
    assert!(empty.tasks.pr_webhook_rate_pct.is_none());
    assert!(empty.tasks.lead_time_median_minutes.is_none());
    assert_eq!(empty.notes.total, 0);
    assert_eq!(empty.members.len(), 2);

    let app = app(db.clone(), Some(pepper.into()));

    // 2. Start & PR-merge-complete 1 task for m1, and start 1 active task for m2
    let (st1, r1) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/start"),
        &m1_key,
        "stats-start-1",
        json!({
            "feature_key": "stats-feat-1",
            "feature_title": "PR 완료 작업",
            "agent_client": "codex",
            "git_branch": "feat/stats-1",
            "scope": [{"type": "PATH", "path": "src/a"}]
        }),
    )
    .await;
    assert_eq!(st1, 201, "{r1}");
    let completed = tcrs_core::complete_tasks_for_merged_pr(
        &db,
        &slug,
        "feat/stats-1",
        "PR #1 merged: stats",
        Some("abcdef0123456789abcdef0123456789abcdef01"),
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    assert_eq!(completed.len(), 1);

    let (st2, r2) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/tasks/start"),
        &m2_key,
        "stats-start-2",
        json!({
            "feature_key": "stats-feat-2",
            "feature_title": "진행중 작업",
            "agent_client": "claude",
            "git_branch": "feat/stats-2",
            "scope": [{"type": "PATH", "path": "src/b"}]
        }),
    )
    .await;
    assert_eq!(st2, 201, "{r2}");

    // 3. Post 2 notes (1 acked, 1 open)
    let (sn1, n1) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &m1_key,
        "stats-note-1",
        json!({"kind": "NOTICE", "title": "공지", "body": "내용"}),
    )
    .await;
    assert_eq!(sn1, 201, "{n1}");
    let n1_id = n1["note_id"].as_str().unwrap();
    let (sa1, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes/{n1_id}/ack"),
        &m1_key,
        "stats-ack-1",
        json!({}),
    )
    .await;
    assert_eq!(sa1, 200);

    let (sn2, _) = http(
        &app,
        "POST",
        &format!("/api/v1/projects/{slug}/notes"),
        &m2_key,
        "stats-note-2",
        json!({"kind": "SHARE", "title": "공유", "body": "내용"}),
    )
    .await;
    assert_eq!(sn2, 201);

    // 4. Insert backup_history rows (RUNNING should not reduce success rate; FAILED should)
    let bid_prefix = Uuid::new_v4().simple().to_string();
    sqlx::query(
        "INSERT INTO backup_history(backup_id, started_at, completed_at, status)
         VALUES ($1, NOW() - interval '2 hours', NOW() - interval '1 hour', 'SUCCESS'),
                ($2, NOW() - interval '30 minutes', NOW() - interval '29 minutes', 'FAILED'),
                ($3, NOW() - interval '10 minutes', NULL, 'RUNNING')",
    )
    .bind(format!("{bid_prefix}-ok"))
    .bind(format!("{bid_prefix}-fail"))
    .bind(format!("{bid_prefix}-run"))
    .execute(&db)
    .await
    .unwrap();

    // Also backdate task 2 beyond 7-day window to verify --days boundary filtering
    sqlx::query(
        "UPDATE tasks SET started_at = NOW() - interval '10 days'
         WHERE project_id = (SELECT id FROM projects WHERE slug = $1)
           AND feature_key = 'stats-feat-2'",
    )
    .bind(&slug)
    .execute(&db)
    .await
    .unwrap();

    let s7 = context_server::stats::project_stats(&db, &slug, Some(7))
        .await
        .unwrap();
    assert_eq!(s7.tasks.total, 1);
    assert_eq!(s7.tasks.pr_webhook_completed, 1);
    assert_eq!(s7.tasks.pr_webhook_rate_pct, Some(100.0));

    let s = context_server::stats::project_stats(&db, &slug, None)
        .await
        .unwrap();
    assert_eq!(s.tasks.total, 2);
    assert_eq!(s.tasks.pr_webhook_completed, 1);
    assert_eq!(s.tasks.pr_webhook_rate_pct, Some(100.0));
    assert_eq!(s.notes.total, 2);
    assert_eq!(s.notes.open, 1);
    assert_eq!(s.notes.acked, 1);
    assert_eq!(s.members.len(), 2); // homonyms kept separate by member_id
    assert!(s.backups.succeeded >= 1);
    assert!(s.backups.failed >= 1);
    assert!(s.backups.running >= 1);
    let expected_rate =
        (s.backups.succeeded as f64) * 100.0 / ((s.backups.succeeded + s.backups.failed) as f64);
    assert!((s.backups.success_rate_pct.unwrap() - expected_rate).abs() < 1e-6);
    assert!(s.backups.latest_succeeded_at.is_some());

    let md = context_server::stats::render_markdown(&s);
    assert!(md.contains(&slug));
    assert!(md.contains("SameName"));
    assert!(md.contains("PR Merge Auto-Completed"));
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL database via DATABASE_URL"]
async fn postgres_security_hardening_v24() {
    let db_url = std::env::var("DATABASE_URL").unwrap();
    let db = PgPool::connect(&db_url).await.unwrap();
    MIGRATIONS.run(&db).await.unwrap();

    // 1. verify_migrations_applied passes on fully migrated DB
    context_server::verify_migrations_applied(&db)
        .await
        .unwrap();

    // 2. revoke_member_keys revokes target-project keys + unexchanged OAuth codes only
    let slug_a = format!("sec-a-{}", Uuid::new_v4().simple());
    let slug_b = format!("sec-b-{}", Uuid::new_v4().simple());
    let pepper = "0123456789abcdef0123456789abcdef";
    let ext = format!("offboard-{}", &Uuid::new_v4().simple().to_string()[..8]);

    let key_a1 = bootstrap(&db, pepper, &slug_a, &ext, "Offboard".into(), "MEMBER")
        .await
        .unwrap();
    let key_a2 = issue_key(&db, pepper, &slug_a, &ext, "second".into(), Some(7))
        .await
        .unwrap();
    let key_b = bootstrap(&db, pepper, &slug_b, &ext, "Offboard".into(), "MEMBER")
        .await
        .unwrap();

    // Seed an unexchanged OAuth auth request for slug_a and slug_b
    let cid = format!("cli-{}", Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO oauth_clients(client_id, client_name, redirect_uris)
         VALUES ($1, 'test', ARRAY['http://127.0.0.1/cb'])",
    )
    .bind(&cid)
    .execute(&db)
    .await
    .unwrap();
    for (st_val, s) in [
        (format!("st-a-{}", Uuid::new_v4().simple()), &slug_a),
        (format!("st-b-{}", Uuid::new_v4().simple()), &slug_b),
    ] {
        sqlx::query(
            "INSERT INTO oauth_auth_requests(
                state, client_id, redirect_uri, code_challenge, project_slug,
                auth_code, github_login, consumed, expires_at
             ) VALUES ($1, $2, 'http://127.0.0.1/cb', 'chal', $3, $4, $5, FALSE, NOW() + interval '5 minutes')",
        )
        .bind(&st_val)
        .bind(&cid)
        .bind(s)
        .bind(format!("code-{st_val}"))
        .bind(&ext)
        .execute(&db)
        .await
        .unwrap();
    }

    let (revoked_keys, deleted_codes) = context_server::revoke_member_keys(&db, &slug_a, &ext)
        .await
        .unwrap();
    assert_eq!(revoked_keys, 2);
    assert_eq!(deleted_codes, 1);

    // Both keys in slug_a are now rejected; key in slug_b still authenticates
    assert!(authenticate(&db, pepper, &key_a1).await.is_err());
    assert!(authenticate(&db, pepper, &key_a2).await.is_err());
    assert!(authenticate(&db, pepper, &key_b).await.is_ok());
    let b_codes: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM oauth_auth_requests WHERE project_slug=$1 AND github_login=$2",
    )
    .bind(&slug_b)
    .bind(&ext)
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(b_codes, 1);

    // 3. Least-privilege non-superuser role check (huginn_app DML-only + verify_migrations_applied)
    let role_name = format!("huginn_app_{}", &Uuid::new_v4().simple().to_string()[..8]);
    let role_pw = "huginn_test_role_pw_12345";
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {role_name} LOGIN PASSWORD '{role_pw}' NOSUPERUSER NOCREATEDB NOCREATEROLE;
         GRANT USAGE ON SCHEMA public TO {role_name};
         GRANT SELECT ON _sqlx_migrations, task_snapshot TO {role_name};
         GRANT SELECT, INSERT ON project_members, api_credentials, task_events, oauth_clients TO {role_name};
         GRANT SELECT, INSERT, UPDATE ON projects, tasks TO {role_name};
         GRANT SELECT, INSERT, UPDATE (display_name) ON members TO {role_name};
         GRANT SELECT, INSERT, DELETE ON idempotency_keys TO {role_name};
         GRANT SELECT, INSERT, UPDATE, DELETE ON task_scopes, team_notes, oauth_auth_requests TO {role_name};
         GRANT USAGE ON SEQUENCE task_events_id_seq TO {role_name};"
    )))
    .execute(&db)
    .await
    .unwrap();

    let mut parsed = url::Url::parse(&db_url).unwrap();
    parsed.set_username(&role_name).unwrap();
    parsed.set_password(Some(role_pw)).unwrap();
    let app_pool = PgPool::connect(parsed.as_str()).await.unwrap();

    context_server::verify_migrations_applied(&app_pool)
        .await
        .unwrap();
    // DDL must fail under least-privilege role
    assert!(
        sqlx::query("CREATE TABLE should_fail_ddl (id INT)")
            .execute(&app_pool)
            .await
            .is_err()
    );
    // Normal app task + note operations succeed under least-privilege role
    let app_router = app(app_pool.clone(), Some(pepper.into()));
    let (st_s, rs) = http(
        &app_router,
        "POST",
        &format!("/api/v1/projects/{slug_b}/tasks/start"),
        &key_b,
        "lp-start-1",
        json!({
            "feature_key": "lp-check",
            "feature_title": "최소권한 확인",
            "agent_client": "codex",
            "scope": [{"type": "PATH", "path": "src/lp"}]
        }),
    )
    .await;
    assert_eq!(st_s, 201, "{rs}");
    let (st_n, rn) = http(
        &app_router,
        "POST",
        &format!("/api/v1/projects/{slug_b}/notes"),
        &key_b,
        "lp-note-1",
        json!({"kind": "SHARE", "title": "lp", "body": "ok"}),
    )
    .await;
    assert_eq!(st_n, 201, "{rn}");

    app_pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA public FROM {role_name};
         REVOKE ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public FROM {role_name};
         REVOKE USAGE ON SCHEMA public FROM {role_name};
         DROP ROLE {role_name};"
    )))
    .execute(&db)
    .await
    .unwrap();

    // 4. Least-privilege backup role check (SELECT all + backup_history INSERT/UPDATE; no tasks UPDATE)
    let bak_role = format!("huginn_bak_{}", &Uuid::new_v4().simple().to_string()[..8]);
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE ROLE {bak_role} LOGIN PASSWORD '{role_pw}' NOSUPERUSER NOCREATEDB NOCREATEROLE;
         GRANT USAGE ON SCHEMA public TO {bak_role};
         GRANT SELECT ON ALL TABLES IN SCHEMA public TO {bak_role};
         GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO {bak_role};
         GRANT INSERT, UPDATE ON backup_history TO {bak_role};"
    )))
    .execute(&db)
    .await
    .unwrap();

    let mut bak_parsed = url::Url::parse(&db_url).unwrap();
    bak_parsed.set_username(&bak_role).unwrap();
    bak_parsed.set_password(Some(role_pw)).unwrap();
    let bak_pool = PgPool::connect(bak_parsed.as_str()).await.unwrap();
    let bid = format!("bak-lp-{}", Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO backup_history(backup_id, started_at, status) VALUES ($1, NOW(), 'RUNNING')",
    )
    .bind(&bid)
    .execute(&bak_pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE backup_history SET status='SUCCESS', completed_at=NOW() WHERE backup_id=$1",
    )
    .bind(&bid)
    .execute(&bak_pool)
    .await
    .unwrap();
    // Backup role must NOT be able to mutate tasks
    assert!(
        sqlx::query("UPDATE tasks SET summary='tampered' WHERE project_id=$1")
            .bind(Uuid::new_v4())
            .execute(&bak_pool)
            .await
            .is_err()
    );
    bak_pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "REVOKE ALL PRIVILEGES ON ALL TABLES IN SCHEMA public FROM {bak_role};
         REVOKE ALL PRIVILEGES ON ALL SEQUENCES IN SCHEMA public FROM {bak_role};
         REVOKE USAGE ON SCHEMA public FROM {bak_role};
         DROP ROLE {bak_role};"
    )))
    .execute(&db)
    .await
    .unwrap();
}
