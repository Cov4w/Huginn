use super::*;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};

#[derive(sqlx::FromRow)]
pub(super) struct Project {
    pub server_epoch: String,
    pub context_version: i64,
    pub recovery_state: String,
    pub next_task_seq: i64,
    pub soft_conflict_patterns: Value,
}

fn optional(s: &mut Option<String>, max: usize) -> Result<()> {
    if let Some(v) = s {
        clean(v, max)?
    }
    Ok(())
}

impl Command {
    fn normalize(&mut self, a: &Actor) -> Result<Option<String>> {
        let admin = a.role == "ADMIN";
        let (project, key) = match self {
            Self::List(x) => (&mut x.project_id, None),
            Self::Context(x) => (&mut x.project_id, None),
            Self::Get(x) => {
                require(!x.task_id.is_empty() && !x.task_id.chars().any(unsafe_char))?;
                (&mut x.project_id, None)
            }
            Self::Check(x) => {
                feature(&mut x.feature_key)?;
                scopes(&mut x.scope, admin)?;
                require(!x.scope.is_empty())?;
                (&mut x.project_id, None)
            }
            Self::Start(x) => {
                feature(&mut x.feature_key)?;
                scopes(&mut x.scope, admin)?;
                require(!x.scope.is_empty())?;
                clean(&mut x.feature_title, 120)?;
                clean(&mut x.agent_client, 64)?;
                optional(&mut x.agent_model, 64)?;
                optional(&mut x.git_branch, 128)?;
                optional(&mut x.override_reason, 200)?;
                require(x.acknowledge_soft_conflict != Some(true) || x.override_reason.is_some())?;
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::Update(x) => {
                require(matches!(
                    x.status.as_deref(),
                    None | Some("IN_PROGRESS" | "PAUSED")
                ))?;
                require(
                    x.heartbeat_only != Some(true)
                        || (x.status.is_none()
                            && x.git_branch.is_none()
                            && x.add_scopes.is_none()
                            && x.remove_scopes.is_none()
                            && x.acknowledge_soft_conflict.is_none()
                            && x.override_reason.is_none()),
                )?;
                optional(&mut x.git_branch, 128)?;
                optional(&mut x.override_reason, 200)?;
                require(x.acknowledge_soft_conflict != Some(true) || x.override_reason.is_some())?;
                if let Some(v) = &mut x.add_scopes {
                    scopes(v, admin)?
                }
                if let Some(v) = &mut x.remove_scopes {
                    scopes(v, true)?
                }
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::Complete(x) => {
                clean(&mut x.summary, 300)?;
                optional(&mut x.git_branch, 128)?;
                if let Some(files) = &mut x.changed_files {
                    require(files.len() <= 200)?;
                    for f in files {
                        *f = path(f, false)?
                    }
                }
                if let Some(h) = &mut x.commit_hash {
                    require(
                        matches!(h.len(), 40 | 64) && h.bytes().all(|b| b.is_ascii_hexdigit()),
                    )?;
                    h.make_ascii_lowercase();
                }
                if let Some(t) = &mut x.test_result {
                    require(matches!(t.status.as_str(), "PASSED" | "FAILED" | "NOT_RUN"))?;
                    optional(&mut t.summary, 300)?;
                    optional(&mut t.command, 256)?;
                }
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::Cancel(x) => {
                require(matches!(
                    x.termination_reason.as_str(),
                    "USER_CANCEL" | "FAILED" | "RECLAIMED_STALE"
                ))?;
                clean(&mut x.cancel_reason, 200)?;
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::ReconcileTask(x) => {
                if !admin {
                    return Err(error(403, "FORBIDDEN"));
                }
                clean(&mut x.member_external_key, 64)?;
                feature(&mut x.feature_key)?;
                scopes(&mut x.scope, true)?;
                require(!x.scope.is_empty())?;
                clean(&mut x.feature_title, 120)?;
                clean(&mut x.agent_client, 64)?;
                optional(&mut x.agent_model, 64)?;
                optional(&mut x.git_branch, 128)?;
                optional(&mut x.receipt_note, 200)?;
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::RecoveryState(x) => {
                if !admin {
                    return Err(error(403, "FORBIDDEN"));
                }
                require(matches!(
                    x.recovery_state.as_str(),
                    "NORMAL" | "RECONCILING"
                ))?;
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::PostNote(x) => {
                require(matches!(x.kind.as_str(), "REQUEST" | "SHARE" | "NOTICE"))?;
                clean(&mut x.title, 120)?;
                clean(&mut x.body, 500)?;
                if let Some(ttl) = x.ttl_hours {
                    require((1..=720).contains(&ttl))?;
                }
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::AckNote(x) => {
                require(!x.note_id.is_empty() && !x.note_id.chars().any(unsafe_char))?;
                (&mut x.project_id, Some(&x.idempotency_key))
            }
            Self::ListNotes(x) => (&mut x.project_id, None),
        };
        a.authorize(project.take().as_deref())?;
        if let Some(k) = key {
            require((8..=128).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic()))?;
            if a.role == "READONLY" {
                return Err(error(403, "FORBIDDEN"));
            }
        }
        Ok(key.cloned())
    }
}

pub async fn execute(db: &PgPool, a: &Actor, cmd: Command) -> Result<(u16, Value)> {
    execute_with_s3(db, a, None, cmd).await
}

pub async fn execute_with_s3(
    db: &PgPool,
    a: &Actor,
    s3: Option<&s3::S3Config>,
    mut cmd: Command,
) -> Result<(u16, Value)> {
    let key = cmd.normalize(a)?;
    let mut tx = db.begin().await?;
    let query = if key.is_some() {
        "SELECT server_epoch,context_version,recovery_state,next_task_seq,soft_conflict_patterns FROM projects WHERE id=$1 FOR NO KEY UPDATE"
    } else {
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        "SELECT server_epoch,context_version,recovery_state,next_task_seq,soft_conflict_patterns FROM projects WHERE id=$1"
    };
    let mut p: Project = sqlx::query_as(query)
        .bind(a.project)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    let mut body = json!({"schema_version":"1.0","_trust_boundary":TRUST,"project_id":a.project,"project_slug":a.slug,"server_epoch":p.server_epoch,"context_version":p.context_version});
    let mut status = 200;
    if let Some(key) = key {
        let is_admin_recovery =
            matches!(cmd, Command::ReconcileTask(_) | Command::RecoveryState(_));
        if !is_admin_recovery && p.recovery_state != "NORMAL" {
            return Err(error(503, "PROJECT_RECONCILING"));
        }
        let hash =
            Sha256::digest(serde_json::to_vec(&cmd).map_err(|_| error(400, "INVALID_INPUT"))?)
                .to_vec();
        let replay = sqlx::query_as::<_, (Vec<u8>, i16, Value)>(
            "SELECT request_hash,response_status,response_body FROM idempotency_keys
             WHERE project_id=$1 AND member_id=$2 AND key=$3",
        )
        .bind(a.project)
        .bind(a.member)
        .bind(&key)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some((old, code, saved)) = replay {
            if old != hash {
                return Err(error(422, "IDEMPOTENCY_KEY_CONFLICT"));
            }
            if saved["server_epoch"] != p.server_epoch {
                return Err(error(409, "SERVER_EPOCH_MISMATCH"));
            }
            return Ok((code as u16, saved));
        }
        if let Command::RecoveryState(x) = &cmd {
            let old_state = p.recovery_state.clone();
            let entering_reconciling =
                x.recovery_state == "RECONCILING" && old_state != "RECONCILING";
            let new_epoch = if entering_reconciling
                || (x.recovery_state == "RECONCILING" && x.rotate_epoch == Some(true))
            {
                format!("ep_{}", Uuid::new_v4())
            } else {
                p.server_epoch.clone()
            };
            p.context_version += 1;
            sqlx::query(
                "UPDATE projects
                 SET recovery_state=$2, server_epoch=$3, context_version=$4, updated_at=statement_timestamp()
                 WHERE id=$1",
            )
            .bind(a.project)
            .bind(&x.recovery_state)
            .bind(&new_epoch)
            .bind(p.context_version)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO task_events(project_id,task_id,actor_member_id,event_type,context_version,payload,created_at)
                 VALUES($1,NULL,$2,'RECOVERY_STATE_CHANGED',$3,$4,statement_timestamp())",
            )
            .bind(a.project)
            .bind(a.member)
            .bind(p.context_version)
            .bind(json!({
                "from": old_state,
                "to": &x.recovery_state,
                "server_epoch": &new_epoch
            }))
            .execute(&mut *tx)
            .await?;
            body["context_version"] = json!(p.context_version);
            body["server_epoch"] = json!(new_epoch);
            body["recovery_state"] = json!(&x.recovery_state);
            sqlx::query(
                "INSERT INTO idempotency_keys(project_id,member_id,key,request_hash,response_status,response_body)
                 VALUES($1,$2,$3,$4,$5,$6)",
            )
            .bind(a.project)
            .bind(a.member)
            .bind(key)
            .bind(hash)
            .bind(200i16)
            .bind(&body)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok((200, body));
        }
        if matches!(cmd, Command::PostNote(_) | Command::AckNote(_)) {
            let note_status = match &cmd {
                Command::PostNote(x) => notes::post(&mut tx, a, x, &mut body).await?,
                Command::AckNote(x) => notes::ack(&mut tx, a, x, &mut body).await?,
                _ => unreachable!(),
            };
            sqlx::query(
                "INSERT INTO idempotency_keys(project_id,member_id,key,request_hash,response_status,response_body)
                 VALUES($1,$2,$3,$4,$5,$6)",
            )
            .bind(a.project)
            .bind(a.member)
            .bind(key)
            .bind(hash)
            .bind(note_status as i16)
            .bind(&body)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok((note_status, body));
        }
        let patterns = soft_patterns(&p.soft_conflict_patterns);
        let (id, event, overridden, override_reason, receipt_note) = match &cmd {
            Command::Start(x) => {
                let overridden = reject_conflicts(
                    &mut tx,
                    a,
                    &patterns,
                    Some(&x.feature_key),
                    &x.scope,
                    None,
                    x.acknowledge_soft_conflict == Some(true),
                )
                .await?;
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM tasks WHERE project_id=$1 AND member_id=$2 AND status IN
                     ('IN_PROGRESS','PAUSED','STALE')",
                )
                .bind(a.project)
                .bind(a.member)
                .fetch_one(&mut *tx)
                .await?;
                if count >= 5 {
                    return Err(error(429, "ACTIVE_TASK_LIMIT_EXCEEDED"));
                }
                let id = sqlx::query_scalar(
                    "INSERT INTO
                     tasks(project_id,display_id,member_id,agent_client,agent_model,
                           feature_key,feature_title,
                           git_branch,status,started_at,updated_at,last_heartbeat_at)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'IN_PROGRESS',
                             statement_timestamp(),statement_timestamp(),statement_timestamp())
                     RETURNING id",
                )
                .bind(a.project)
                .bind(format!("TASK-{:04}", p.next_task_seq))
                .bind(a.member)
                .bind(&x.agent_client)
                .bind(&x.agent_model)
                .bind(&x.feature_key)
                .bind(&x.feature_title)
                .bind(&x.git_branch)
                .fetch_one(&mut *tx)
                .await?;
                add(&mut tx, a, id, &x.scope).await?;
                status = 201;
                p.next_task_seq += 1;
                (
                    id,
                    "TASK_STARTED",
                    overridden,
                    x.override_reason.as_deref(),
                    None,
                )
            }
            Command::ReconcileTask(x) => {
                if p.recovery_state != "RECONCILING" {
                    return Err(error(409, "INVALID_STATE_TRANSITION"));
                }
                let target_member: Uuid = sqlx::query_scalar(
                    "SELECT pm.member_id
                     FROM project_members pm
                     JOIN members m ON m.id = pm.member_id
                     WHERE pm.project_id=$1 AND m.external_key=$2 AND m.is_active",
                )
                .bind(a.project)
                .bind(&x.member_external_key)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| error(404, "MEMBER_NOT_FOUND"))?;
                reject_conflicts(
                    &mut tx,
                    a,
                    &patterns,
                    Some(&x.feature_key),
                    &x.scope,
                    None,
                    false,
                )
                .await?;
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM tasks WHERE project_id=$1 AND member_id=$2 AND status IN
                     ('IN_PROGRESS','PAUSED','STALE')",
                )
                .bind(a.project)
                .bind(target_member)
                .fetch_one(&mut *tx)
                .await?;
                if count >= 5 {
                    return Err(error(429, "ACTIVE_TASK_LIMIT_EXCEEDED"));
                }
                let id = sqlx::query_scalar(
                    "INSERT INTO
                     tasks(project_id,display_id,member_id,agent_client,agent_model,
                           feature_key,feature_title,
                           git_branch,status,started_at,updated_at,last_heartbeat_at)
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'IN_PROGRESS',
                             statement_timestamp(),statement_timestamp(),statement_timestamp())
                     RETURNING id",
                )
                .bind(a.project)
                .bind(format!("TASK-{:04}", p.next_task_seq))
                .bind(target_member)
                .bind(&x.agent_client)
                .bind(&x.agent_model)
                .bind(&x.feature_key)
                .bind(&x.feature_title)
                .bind(&x.git_branch)
                .fetch_one(&mut *tx)
                .await?;
                add(&mut tx, a, id, &x.scope).await?;
                status = 201;
                p.next_task_seq += 1;
                (
                    id,
                    "TASK_RECONCILED",
                    vec![],
                    None,
                    x.receipt_note.as_deref(),
                )
            }
            _ => {
                let (id, ev, ov, reason) = change(&mut tx, a, &p, &patterns, &cmd).await?;
                (id, ev, ov, reason, None)
            }
        };
        p.context_version += 1;
        sqlx::query(
            "UPDATE projects SET context_version=$2,next_task_seq=$3,
             updated_at=statement_timestamp()
             WHERE id=$1",
        )
        .bind(a.project)
        .bind(p.context_version)
        .bind(p.next_task_seq)
        .execute(&mut *tx)
        .await?;
        let task: Value = sqlx::query_scalar(
            "INSERT INTO
             task_events(project_id,task_id,actor_member_id,event_type,context_version,
                         payload,created_at)
             SELECT project_id,id,$3,$4,$5,
                    CASE WHEN $6::text IS NULL THEN jsonb_build_object('task',task)
                         ELSE jsonb_build_object('task',task,'receipt_note',$6) END,
                    statement_timestamp() FROM
             task_snapshot WHERE project_id=$1 AND id=$2 RETURNING payload->'task'",
        )
        .bind(a.project)
        .bind(id)
        .bind(a.member)
        .bind(event)
        .bind(p.context_version)
        .bind(receipt_note)
        .fetch_one(&mut *tx)
        .await?;
        if !overridden.is_empty() {
            sqlx::query(
                "INSERT INTO
                 task_events(project_id,task_id,actor_member_id,event_type,context_version,
                             payload,created_at)
                 VALUES ($1,$2,$3,'SOFT_CONFLICT_OVERRIDDEN',$4,$5,statement_timestamp())",
            )
            .bind(a.project)
            .bind(id)
            .bind(a.member)
            .bind(p.context_version)
            .bind(json!({
                "override_reason": override_reason,
                "overridden_conflicts": &overridden
            }))
            .execute(&mut *tx)
            .await?;
        }
        body["context_version"] = json!(p.context_version);
        body["warnings"] = Value::Array(overridden);
        for k in [
            "task_id",
            "task_version",
            "status",
            "started_at",
            "updated_at",
            "completed_at",
            "verification_level",
            "pr_merged",
        ] {
            body[k] = task[k].clone()
        }
        sqlx::query(
            "INSERT INTO
             idempotency_keys(project_id,member_id,key,request_hash,
                             response_status,response_body)
             VALUES($1,$2,$3,$4,$5,$6)",
        )
        .bind(a.project)
        .bind(a.member)
        .bind(key)
        .bind(hash)
        .bind(status as i16)
        .bind(&body)
        .execute(&mut *tx)
        .await?;
    } else {
        match cmd {
            Command::Check(x) => {
                let patterns = soft_patterns(&p.soft_conflict_patterns);
                let hits =
                    conflicts(&mut tx, a, &patterns, Some(&x.feature_key), &x.scope, None).await?;
                body["advisory_only"] = json!(true);
                body["has_conflict"] = json!(!hits.is_empty());
                body["conflicts"] = Value::Array(hits);
            }
            Command::Get(x) => {
                let (id, task): (Uuid, Value) = sqlx::query_as(
                    "SELECT id,task FROM task_snapshot WHERE project_id=$1 AND display_id=$2",
                )
                .bind(a.project)
                .bind(x.task_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| error(404, "TASK_NOT_FOUND"))?;
                body.as_object_mut()
                    .unwrap()
                    .extend(task.as_object().unwrap().clone());
                if x.include_events.unwrap_or(false) {
                    body["events"] = Value::Array(
                        sqlx::query_scalar(
                            "SELECT
                         jsonb_build_object('event_type',event_type,
                         'context_version',context_version,
                         'actor_member_id',actor_member_id,'created_at',created_at)
                         FROM task_events WHERE project_id=$1 AND task_id=$2
                         ORDER BY context_version DESC,id DESC LIMIT 20",
                        )
                        .bind(a.project)
                        .bind(id)
                        .fetch_all(&mut *tx)
                        .await?,
                    );
                }
            }
            Command::Context(_) | Command::List(_) => {
                context::page(&mut tx, a, &p, s3, cmd, &mut body).await?
            }
            Command::ListNotes(x) => notes::list(&mut tx, a, &p, &x, &mut body).await?,
            _ => unreachable!(),
        }
    }
    tx.commit().await?;
    Ok((status, body))
}

async fn conflicts(
    db: &mut PgConnection,
    a: &Actor,
    patterns: &[String],
    feature: Option<&str>,
    requested: &[Scope],
    exclude: Option<Uuid>,
) -> Result<Vec<Value>> {
    let mut hits = vec![];
    let mut seen = std::collections::BTreeSet::new();
    if let Some(feat) = feature {
        type FeatureRow = (String, String, String, String);
        let rows = sqlx::query_as::<_, FeatureRow>(
            "SELECT t.display_id,m.display_name,t.status,t.feature_key
             FROM tasks t JOIN members m ON m.id=t.member_id
             WHERE t.project_id=$1 AND t.id IS DISTINCT FROM $2
             AND t.status IN ('IN_PROGRESS','PAUSED','STALE')
             AND t.feature_key=$3
             ORDER BY t.display_id",
        )
        .bind(a.project)
        .bind(exclude)
        .bind(feat)
        .fetch_all(&mut *db)
        .await?;
        for (id, name, status, key) in rows {
            if seen.insert((
                id.clone(),
                "",
                "FEATURE_ALREADY_ACTIVE",
                String::new(),
                String::new(),
            )) {
                hits.push(json!({
                    "task_id": id,
                    "member_name": name,
                    "status": status,
                    "feature_key": key,
                    "scope_type": Value::Null,
                    "conflicting_scope": Value::Null,
                    "requested_scope": Value::Null,
                    "conflict_kind": "FEATURE_ALREADY_ACTIVE",
                    "severity": "HARD"
                }));
            }
        }
    }
    type ScopeRow = (String, String, String, String, String);
    for s in requested.iter().filter(|s| s.kind == "PATH") {
        let rows = if s.path == "." {
            sqlx::query_as::<_, ScopeRow>(
                "SELECT t.display_id,m.display_name,t.status,t.feature_key,s.normalized_path
                 FROM task_scopes s
                 JOIN tasks t ON t.project_id=s.project_id AND t.id=s.task_id
                 JOIN members m ON m.id=t.member_id
                 WHERE s.project_id=$1 AND s.scope_type='PATH' AND s.is_active=TRUE
                 AND t.id IS DISTINCT FROM $2
                 AND t.status IN ('IN_PROGRESS','PAUSED','STALE')
                 ORDER BY t.display_id,s.normalized_path",
            )
            .bind(a.project)
            .bind(exclude)
            .fetch_all(&mut *db)
            .await?
        } else {
            let anc = ancestors(&s.path);
            let low = format!("{}/", s.path);
            let high = format!("{}0", s.path);
            sqlx::query_as::<_, ScopeRow>(
                "SELECT t.display_id,m.display_name,t.status,t.feature_key,s.normalized_path
                 FROM task_scopes s
                 JOIN tasks t ON t.project_id=s.project_id AND t.id=s.task_id
                 JOIN members m ON m.id=t.member_id
                 WHERE s.project_id=$1 AND s.scope_type='PATH' AND s.is_active=TRUE
                 AND t.id IS DISTINCT FROM $2
                 AND t.status IN ('IN_PROGRESS','PAUSED','STALE')
                 AND (
                     s.normalized_path COLLATE \"C\" = ANY($3::text[])
                     OR (s.normalized_path COLLATE \"C\" >= $4 COLLATE \"C\"
                         AND s.normalized_path COLLATE \"C\" < $5 COLLATE \"C\")
                 )
                 ORDER BY t.display_id,s.normalized_path",
            )
            .bind(a.project)
            .bind(exclude)
            .bind(&anc)
            .bind(&low)
            .bind(&high)
            .fetch_all(&mut *db)
            .await?
        };
        for (id, name, status, key, existing) in rows {
            if let Some(why) = overlap("PATH", &existing, &s.path)
                && seen.insert((id.clone(), "PATH", why, existing.clone(), s.path.clone()))
            {
                let severity =
                    if is_soft_path(&existing, patterns) && is_soft_path(&s.path, patterns) {
                        "SOFT"
                    } else {
                        "HARD"
                    };
                hits.push(json!({
                    "task_id": id,
                    "member_name": name,
                    "status": status,
                    "feature_key": key,
                    "scope_type": "PATH",
                    "conflicting_scope": existing,
                    "requested_scope": s.path,
                    "conflict_kind": why,
                    "severity": severity
                }));
            }
        }
    }
    for kind in ["MODULE", "API"] {
        let paths: Vec<String> = requested
            .iter()
            .filter(|s| s.kind == kind)
            .map(|s| s.path.clone())
            .collect();
        if paths.is_empty() {
            continue;
        }
        let rows = sqlx::query_as::<_, ScopeRow>(
            "SELECT t.display_id,m.display_name,t.status,t.feature_key,s.normalized_path
             FROM task_scopes s
             JOIN tasks t ON t.project_id=s.project_id AND t.id=s.task_id
             JOIN members m ON m.id=t.member_id
             WHERE s.project_id=$1
             AND s.scope_type IN ('MODULE','API')
             AND s.scope_type=$3
             AND s.is_active=TRUE
             AND s.normalized_path COLLATE \"C\" = ANY($4::text[])
             AND t.id IS DISTINCT FROM $2
             AND t.status IN ('IN_PROGRESS','PAUSED','STALE')
             ORDER BY t.display_id,s.normalized_path",
        )
        .bind(a.project)
        .bind(exclude)
        .bind(kind)
        .bind(&paths)
        .fetch_all(&mut *db)
        .await?;
        for (id, name, status, key, existing) in rows {
            if seen.insert((
                id.clone(),
                kind,
                "EXACT_MATCH",
                existing.clone(),
                existing.clone(),
            )) {
                hits.push(json!({
                    "task_id": id,
                    "member_name": name,
                    "status": status,
                    "feature_key": key,
                    "scope_type": kind,
                    "conflicting_scope": existing,
                    "requested_scope": existing,
                    "conflict_kind": "EXACT_MATCH",
                    "severity": "HARD"
                }));
            }
        }
    }
    Ok(hits)
}
async fn reject_conflicts(
    db: &mut PgConnection,
    a: &Actor,
    patterns: &[String],
    feature: Option<&str>,
    requested: &[Scope],
    exclude: Option<Uuid>,
    acknowledge_soft: bool,
) -> Result<Vec<Value>> {
    let hits = conflicts(db, a, patterns, feature, requested, exclude).await?;
    if hits.is_empty() {
        return Ok(vec![]);
    }
    if hits
        .iter()
        .any(|x| x["conflict_kind"] == "FEATURE_ALREADY_ACTIVE")
    {
        let mut e = error(409, "FEATURE_ALREADY_ACTIVE");
        e.details = json!({"conflicting_tasks": hits});
        return Err(e);
    }
    if hits.iter().any(|x| x["severity"] != "SOFT") {
        let mut e = error(409, "SCOPE_OVERLAP");
        e.details = json!({"conflicting_tasks": hits});
        return Err(e);
    }
    if !acknowledge_soft {
        let mut e = error(409, "SOFT_CONFLICT_REQUIRES_CONFIRMATION");
        e.details = json!({"conflicting_tasks": hits});
        return Err(e);
    }
    Ok(hits)
}
async fn add(db: &mut PgConnection, a: &Actor, id: Uuid, v: &[Scope]) -> Result<()> {
    for s in v {
        sqlx::query(
            "INSERT INTO task_scopes(project_id,task_id,scope_type,normalized_path)
             VALUES($1,$2,$3,$4)
             ON CONFLICT(project_id,task_id,scope_type,normalized_path) DO UPDATE
             SET is_active=true",
        )
        .bind(a.project)
        .bind(id)
        .bind(&s.kind)
        .bind(&s.path)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}
async fn change<'a>(
    db: &mut PgConnection,
    a: &Actor,
    p: &Project,
    patterns: &[String],
    cmd: &'a Command,
) -> Result<(Uuid, &'static str, Vec<Value>, Option<&'a str>)> {
    let (display, version, epoch, target, branch, event) = match cmd {
        Command::Update(x) => (
            &x.task_id,
            x.expected_version,
            &x.server_epoch,
            x.status.as_deref(),
            x.git_branch.as_deref(),
            "TASK_UPDATED",
        ),
        Command::Complete(x) => (
            &x.task_id,
            x.expected_version,
            &x.server_epoch,
            Some("COMPLETED"),
            x.git_branch.as_deref(),
            "TASK_COMPLETED",
        ),
        Command::Cancel(x) => (
            &x.task_id,
            x.expected_version,
            &x.server_epoch,
            Some("CANCELLED"),
            None,
            "TASK_CANCELLED",
        ),
        _ => unreachable!(),
    };
    require(version >= 1 && !display.is_empty() && !display.chars().any(unsafe_char))?;
    if epoch != &p.server_epoch {
        return Err(error(409, "SERVER_EPOCH_MISMATCH"));
    }
    let (id, member, current, from, old_branch): (Uuid, Uuid, i64, String, Option<String>) =
        sqlx::query_as(
            "SELECT id,member_id,version,status,git_branch FROM tasks WHERE project_id=$1 AND
         display_id=$2 FOR UPDATE",
        )
        .bind(a.project)
        .bind(display)
        .fetch_optional(&mut *db)
        .await?
        .ok_or_else(|| error(404, "TASK_NOT_FOUND"))?;
    let owner = member == a.member;
    if !owner && a.role != "ADMIN" {
        return Err(error(403, "FORBIDDEN_NOT_OWNER"));
    }
    if version != current {
        return Err(error(409, "TASK_VERSION_MISMATCH"));
    }
    let to = target.unwrap_or(&from);
    transition(
        &from,
        to,
        owner,
        matches!(cmd,Command::Cancel(x) if x.termination_reason=="RECLAIMED_STALE"),
    )?;
    let mut overridden = vec![];
    let mut override_reason = None;
    match cmd {
        Command::Update(x) => {
            if let Some(v) = &x.remove_scopes {
                for s in v {
                    let removed = sqlx::query(
                        "DELETE FROM task_scopes WHERE project_id=$1 AND task_id=$2
                         AND scope_type=$3 AND normalized_path=$4 AND is_active",
                    )
                    .bind(a.project)
                    .bind(id)
                    .bind(&s.kind)
                    .bind(&s.path)
                    .execute(&mut *db)
                    .await?;
                    require(removed.rows_affected() == 1)?;
                }
            }
            if let Some(v) = &x.add_scopes {
                overridden = reject_conflicts(
                    db,
                    a,
                    patterns,
                    None,
                    v,
                    Some(id),
                    x.acknowledge_soft_conflict == Some(true),
                )
                .await?;
                override_reason = x.override_reason.as_deref();
                add(db, a, id, v).await?;
            }
            let n: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM task_scopes WHERE project_id=$1 AND task_id=$2 AND is_active",
            )
            .bind(a.project)
            .bind(id)
            .fetch_one(&mut *db)
            .await?;
            require((1..=30).contains(&n))?;
        }
        Command::Complete(x) => {
            let level = if x.commit_hash.is_none() {
                "SELF_REPORTED"
            } else if x.test_result.as_ref().is_some_and(|t| t.status == "PASSED") {
                "TEST_VERIFIED"
            } else if branch.or(old_branch.as_deref()).is_some() {
                "COMMIT_VERIFIED"
            } else {
                "SELF_REPORTED"
            };
            sqlx::query(
                "UPDATE tasks SET
                 summary=$3,changed_files=$4,commit_hash=$5,test_result=$6,
                 verification_level=$7 WHERE project_id=$1 AND id=$2",
            )
            .bind(a.project)
            .bind(id)
            .bind(&x.summary)
            .bind(json!(x.changed_files.as_deref().unwrap_or_default()))
            .bind(&x.commit_hash)
            .bind(x.test_result.as_ref().map(|v| json!(v)))
            .bind(level)
            .execute(&mut *db)
            .await?;
        }
        Command::Cancel(x) => {
            sqlx::query(
                "UPDATE tasks SET termination_reason=$3,cancel_reason=$4
                 WHERE project_id=$1 AND id=$2",
            )
            .bind(a.project)
            .bind(id)
            .bind(&x.termination_reason)
            .bind(&x.cancel_reason)
            .execute(&mut *db)
            .await?;
        }
        _ => unreachable!(),
    }
    let terminal = matches!(to, "CANCELLED" | "COMPLETED");
    let completed = to == "COMPLETED";
    sqlx::query(
        "UPDATE tasks SET
         status=$3,version=version+1,git_branch=coalesce($4,git_branch),
         updated_at=statement_timestamp(),last_heartbeat_at=statement_timestamp(),
         completed_at=CASE
         WHEN $5 THEN statement_timestamp() ELSE completed_at END WHERE project_id=$1 AND id=$2",
    )
    .bind(a.project)
    .bind(id)
    .bind(to)
    .bind(branch)
    .bind(completed)
    .execute(&mut *db)
    .await?;
    if terminal {
        sqlx::query("UPDATE task_scopes SET is_active=false WHERE project_id=$1 AND task_id=$2")
            .bind(a.project)
            .bind(id)
            .execute(db)
            .await?;
    }
    Ok((id, event, overridden, override_reason))
}

pub async fn sweep_stale_tasks(db: &PgPool) -> Result<u64> {
    let project_ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT t.project_id
         FROM tasks t
         JOIN projects p ON p.id = t.project_id
         WHERE p.recovery_state = 'NORMAL'
           AND (
             (t.status = 'IN_PROGRESS'
              AND t.last_heartbeat_at <= NOW() - make_interval(hours => p.stale_threshold_hours))
             OR (t.status = 'PAUSED'
                 AND t.last_heartbeat_at <= NOW() - make_interval(hours => LEAST(p.stale_threshold_hours * 3, 720)))
           )
         ORDER BY t.project_id",
    )
    .fetch_all(db)
    .await?;

    let mut total = 0u64;
    for project_id in project_ids {
        let mut tx = db.begin().await?;
        sqlx::query("SET LOCAL TIME ZONE 'UTC'")
            .execute(&mut *tx)
            .await?;
        let Some((mut ctx_ver, state, threshold)): Option<(i64, String, i32)> = sqlx::query_as(
            "SELECT context_version, recovery_state, stale_threshold_hours
             FROM projects WHERE id=$1 FOR NO KEY UPDATE",
        )
        .bind(project_id)
        .fetch_optional(&mut *tx)
        .await?
        else {
            continue;
        };
        if state != "NORMAL" {
            continue;
        }
        let paused_threshold = (threshold.saturating_mul(3)).min(720);
        let task_ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM tasks
             WHERE project_id=$1
               AND (
                 (status='IN_PROGRESS' AND last_heartbeat_at <= statement_timestamp() - make_interval(hours => $2))
                 OR (status='PAUSED' AND last_heartbeat_at <= statement_timestamp() - make_interval(hours => $3))
               )
             ORDER BY id
             FOR UPDATE",
        )
        .bind(project_id)
        .bind(threshold)
        .bind(paused_threshold)
        .fetch_all(&mut *tx)
        .await?;
        if task_ids.is_empty() {
            continue;
        }
        for task_id in &task_ids {
            ctx_ver += 1;
            sqlx::query(
                "UPDATE tasks
                 SET status='STALE', version=version+1, updated_at=statement_timestamp()
                 WHERE project_id=$1 AND id=$2",
            )
            .bind(project_id)
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO task_events(project_id,task_id,actor_member_id,event_type,context_version,payload,created_at)
                 SELECT project_id,id,NULL,'TASK_STALE',$3,jsonb_build_object('task',task),statement_timestamp()
                 FROM task_snapshot WHERE project_id=$1 AND id=$2",
            )
            .bind(project_id)
            .bind(task_id)
            .bind(ctx_ver)
            .execute(&mut *tx)
            .await?;
        }
        sqlx::query(
            "UPDATE projects SET context_version=$2, updated_at=statement_timestamp() WHERE id=$1",
        )
        .bind(project_id)
        .bind(ctx_ver)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        total += task_ids.len() as u64;
    }
    Ok(total)
}

pub async fn cleanup_idempotency_keys(db: &PgPool, ttl_hours: i32) -> Result<u64> {
    let ttl = ttl_hours.clamp(24, 168);
    let res = sqlx::query(
        "DELETE FROM idempotency_keys WHERE created_at < NOW() - make_interval(hours => $1)",
    )
    .bind(ttl)
    .execute(db)
    .await?;
    Ok(res.rows_affected())
}

pub async fn complete_tasks_for_merged_pr(
    db: &PgPool,
    project_slug: &str,
    branch: &str,
    summary: &str,
    commit_hash: Option<&str>,
    merged_at: &str,
) -> Result<Vec<String>> {
    let mut branch = branch.to_owned();
    clean(&mut branch, 128)?;
    require(!matches!(branch.as_str(), "main" | "master" | "develop"))?;
    let mut summary = summary.to_owned();
    clean(&mut summary, 300)?;
    require(!merged_at.trim().is_empty())?;
    let commit = match commit_hash {
        Some(h) if matches!(h.len(), 40 | 64) && h.bytes().all(|b| b.is_ascii_hexdigit()) => {
            Some(h.to_ascii_lowercase())
        }
        _ => None,
    };
    let verification_level = if commit.is_some() {
        "COMMIT_VERIFIED"
    } else {
        "SELF_REPORTED"
    };

    let mut tx = db.begin().await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;
    let Some((project_id, mut ctx_ver, state)): Option<(Uuid, i64, String)> = sqlx::query_as(
        "SELECT id, context_version, recovery_state
         FROM projects WHERE slug=$1 FOR NO KEY UPDATE",
    )
    .bind(project_slug)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Err(error(404, "PROJECT_NOT_FOUND"));
    };
    if state != "NORMAL" {
        return Err(error(503, "PROJECT_RECONCILING"));
    }

    let matched: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, display_id FROM tasks
         WHERE project_id=$1
           AND status IN ('IN_PROGRESS', 'PAUSED', 'STALE')
           AND git_branch=$2
           AND started_at <= $3::timestamptz
         ORDER BY id
         FOR UPDATE",
    )
    .bind(project_id)
    .bind(&branch)
    .bind(merged_at)
    .fetch_all(&mut *tx)
    .await?;
    if matched.is_empty() {
        return Ok(vec![]);
    }

    let mut completed_ids = Vec::with_capacity(matched.len());
    for (task_id, display_id) in matched {
        ctx_ver += 1;
        sqlx::query(
            "UPDATE tasks
             SET status='COMPLETED', version=version+1, summary=$3, commit_hash=$4,
                 verification_level=$5, updated_at=statement_timestamp(),
                 last_heartbeat_at=statement_timestamp(), completed_at=statement_timestamp()
             WHERE project_id=$1 AND id=$2",
        )
        .bind(project_id)
        .bind(task_id)
        .bind(&summary)
        .bind(&commit)
        .bind(verification_level)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE task_scopes SET is_active=false WHERE project_id=$1 AND task_id=$2")
            .bind(project_id)
            .bind(task_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO task_events(project_id,task_id,actor_member_id,event_type,context_version,payload,created_at)
             SELECT project_id,id,NULL,'TASK_COMPLETED',$3,
                    jsonb_build_object('task',task,'source','github_pr_merge'),statement_timestamp()
             FROM task_snapshot WHERE project_id=$1 AND id=$2",
        )
        .bind(project_id)
        .bind(task_id)
        .bind(ctx_ver)
        .execute(&mut *tx)
        .await?;
        completed_ids.push(display_id);
    }
    sqlx::query(
        "UPDATE projects SET context_version=$2, updated_at=statement_timestamp() WHERE id=$1",
    )
    .bind(project_id)
    .bind(ctx_ver)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(completed_ids)
}
