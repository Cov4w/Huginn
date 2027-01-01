use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;
use std::collections::BTreeMap;
use tcrs_core::{Result, error};
use uuid::Uuid;

#[derive(Debug, Serialize)]
pub struct ProjectStats {
    pub slug: String,
    pub context_version: i64,
    pub recovery_state: String,
    pub member_count: i64,
    pub window_days: Option<i32>,
    pub generated_at: DateTime<Utc>,
    pub tasks: TaskStats,
    pub notes: NoteStats,
    pub members: Vec<MemberStats>,
    pub backups: BackupStats,
}

#[derive(Debug, Serialize)]
pub struct TaskStats {
    pub total: i64,
    pub by_status: BTreeMap<String, i64>,
    pub by_verification_level: BTreeMap<String, i64>,
    pub by_agent_client: BTreeMap<String, i64>,
    pub lead_time_avg_minutes: Option<f64>,
    pub lead_time_median_minutes: Option<f64>,
    pub pr_webhook_completed: i64,
    pub pr_webhook_rate_pct: Option<f64>,
    pub stale_events: i64,
}

#[derive(Debug, Serialize)]
pub struct NoteStats {
    pub total: i64,
    pub by_kind: BTreeMap<String, i64>,
    pub open: i64,
    pub acked: i64,
    pub expired: i64,
    pub median_ack_minutes: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct MemberStats {
    pub member_id: Uuid,
    pub display_name: String,
    pub tasks_started: i64,
    pub tasks_completed: i64,
    pub notes_posted: i64,
    pub notes_acked: i64,
}

#[derive(Debug, Serialize)]
pub struct BackupStats {
    pub total: i64,
    pub running: i64,
    pub succeeded: i64,
    pub failed: i64,
    pub success_rate_pct: Option<f64>,
    pub latest_succeeded_at: Option<DateTime<Utc>>,
}

pub async fn project_stats(db: &PgPool, slug: &str, days: Option<i32>) -> Result<ProjectStats> {
    if let Some(d) = days
        && !(1..=365).contains(&d)
    {
        return Err(error(400, "INVALID_INPUT"));
    }

    let mut tx = db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL TIME ZONE 'UTC'")
        .execute(&mut *tx)
        .await?;

    let now: DateTime<Utc> = sqlx::query_scalar("SELECT statement_timestamp()")
        .fetch_one(&mut *tx)
        .await?;
    let cutoff = days.map(|d| now - Duration::days(i64::from(d)));

    let Some((project_id, context_version, recovery_state)): Option<(Uuid, i64, String)> =
        sqlx::query_as("SELECT id, context_version, recovery_state FROM projects WHERE slug = $1")
            .bind(slug)
            .fetch_optional(&mut *tx)
            .await?
    else {
        return Err(error(404, "PROJECT_NOT_FOUND"));
    };

    let member_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM project_members pm
         JOIN members m ON m.id = pm.member_id
         WHERE pm.project_id = $1 AND m.is_active = TRUE",
    )
    .bind(project_id)
    .fetch_one(&mut *tx)
    .await?;

    let (task_total, avg_min, med_min, completed_total, pr_completed): (
        i64,
        Option<f64>,
        Option<f64>,
        i64,
        i64,
    ) = sqlx::query_as(
        "SELECT
            count(*),
            AVG(EXTRACT(EPOCH FROM (t.completed_at - t.started_at)) / 60.0)
                FILTER (WHERE t.status = 'COMPLETED' AND t.completed_at IS NOT NULL)::float8,
            PERCENTILE_CONT(0.5) WITHIN GROUP (
                ORDER BY EXTRACT(EPOCH FROM (t.completed_at - t.started_at)) / 60.0
            ) FILTER (WHERE t.status = 'COMPLETED' AND t.completed_at IS NOT NULL)::float8,
            count(*) FILTER (WHERE t.status = 'COMPLETED'),
            count(*) FILTER (
                WHERE t.status = 'COMPLETED' AND EXISTS (
                    SELECT 1 FROM task_events te
                    WHERE te.project_id = t.project_id
                      AND te.task_id = t.id
                      AND te.event_type = 'TASK_COMPLETED'
                      AND te.payload->>'source' = 'github_pr_merge'
                )
            )
         FROM tasks t
         WHERE t.project_id = $1
           AND ($2::timestamptz IS NULL OR t.started_at >= $2)",
    )
    .bind(project_id)
    .bind(cutoff)
    .fetch_one(&mut *tx)
    .await?;

    let by_status = grouped_counts(
        sqlx::query_as(
            "SELECT status, count(*) FROM tasks
             WHERE project_id = $1 AND ($2::timestamptz IS NULL OR started_at >= $2)
             GROUP BY status",
        )
        .bind(project_id)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?,
    );
    let by_verification_level = grouped_counts(
        sqlx::query_as(
            "SELECT verification_level, count(*) FROM tasks
             WHERE project_id = $1 AND ($2::timestamptz IS NULL OR started_at >= $2)
             GROUP BY verification_level",
        )
        .bind(project_id)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?,
    );
    let by_agent_client = grouped_counts(
        sqlx::query_as(
            "SELECT agent_client, count(*) FROM tasks
             WHERE project_id = $1 AND ($2::timestamptz IS NULL OR started_at >= $2)
             GROUP BY agent_client",
        )
        .bind(project_id)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?,
    );

    let stale_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM task_events
         WHERE project_id = $1 AND event_type = 'TASK_STALE'
           AND ($2::timestamptz IS NULL OR created_at >= $2)",
    )
    .bind(project_id)
    .bind(cutoff)
    .fetch_one(&mut *tx)
    .await?;

    let pr_webhook_rate_pct = if completed_total > 0 {
        Some((pr_completed as f64) * 100.0 / (completed_total as f64))
    } else {
        None
    };

    let (note_total, note_open, note_acked, note_expired, note_med_ack): (
        i64,
        i64,
        i64,
        i64,
        Option<f64>,
    ) = sqlx::query_as(
        "SELECT
            count(*),
            count(*) FILTER (WHERE acked_at IS NULL AND expires_at > $3),
            count(*) FILTER (WHERE acked_at IS NOT NULL),
            count(*) FILTER (WHERE acked_at IS NULL AND expires_at <= $3),
            PERCENTILE_CONT(0.5) WITHIN GROUP (
                ORDER BY EXTRACT(EPOCH FROM (acked_at - created_at)) / 60.0
            ) FILTER (WHERE acked_at IS NOT NULL)::float8
         FROM team_notes
         WHERE project_id = $1
           AND ($2::timestamptz IS NULL OR created_at >= $2)",
    )
    .bind(project_id)
    .bind(cutoff)
    .bind(now)
    .fetch_one(&mut *tx)
    .await?;

    let notes_by_kind = grouped_counts(
        sqlx::query_as(
            "SELECT kind, count(*) FROM team_notes
             WHERE project_id = $1 AND ($2::timestamptz IS NULL OR created_at >= $2)
             GROUP BY kind",
        )
        .bind(project_id)
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await?,
    );

    let member_rows: Vec<(Uuid, String, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT
            m.id,
            m.display_name,
            COALESCE(t.started, 0),
            COALESCE(t.completed, 0),
            COALESCE(np.posted, 0),
            COALESCE(na.acked, 0)
         FROM project_members pm
         JOIN members m ON m.id = pm.member_id
         LEFT JOIN (
             SELECT member_id,
                    count(*) AS started,
                    count(*) FILTER (WHERE status = 'COMPLETED') AS completed
             FROM tasks
             WHERE project_id = $1 AND ($2::timestamptz IS NULL OR started_at >= $2)
             GROUP BY member_id
         ) t ON t.member_id = m.id
         LEFT JOIN (
             SELECT author_member_id AS member_id, count(*) AS posted
             FROM team_notes
             WHERE project_id = $1 AND ($2::timestamptz IS NULL OR created_at >= $2)
             GROUP BY author_member_id
         ) np ON np.member_id = m.id
         LEFT JOIN (
             SELECT acked_by_member_id AS member_id, count(*) AS acked
             FROM team_notes
             WHERE project_id = $1 AND acked_by_member_id IS NOT NULL
               AND ($2::timestamptz IS NULL OR created_at >= $2)
             GROUP BY acked_by_member_id
         ) na ON na.member_id = m.id
         WHERE pm.project_id = $1
         ORDER BY COALESCE(t.started, 0) DESC, COALESCE(np.posted, 0) DESC, m.id",
    )
    .bind(project_id)
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await?;

    let members = member_rows
        .into_iter()
        .map(
            |(
                member_id,
                display_name,
                tasks_started,
                tasks_completed,
                notes_posted,
                notes_acked,
            )| {
                MemberStats {
                    member_id,
                    display_name,
                    tasks_started,
                    tasks_completed,
                    notes_posted,
                    notes_acked,
                }
            },
        )
        .collect();

    let (b_total, b_running, b_succeeded, b_failed, b_rate, b_latest): (
        i64,
        i64,
        i64,
        i64,
        Option<f64>,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT
            count(*),
            count(*) FILTER (WHERE status = 'RUNNING'),
            count(*) FILTER (WHERE status = 'SUCCESS'),
            count(*) FILTER (WHERE status = 'FAILED'),
            (100.0 * count(*) FILTER (WHERE status = 'SUCCESS')::float8
                / NULLIF(count(*) FILTER (WHERE status IN ('SUCCESS', 'FAILED')), 0))::float8,
            MAX(completed_at) FILTER (WHERE status = 'SUCCESS')
         FROM backup_history
         WHERE $1::timestamptz IS NULL OR started_at >= $1",
    )
    .bind(cutoff)
    .fetch_one(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(ProjectStats {
        slug: slug.to_owned(),
        context_version,
        recovery_state,
        member_count,
        window_days: days,
        generated_at: now,
        tasks: TaskStats {
            total: task_total,
            by_status,
            by_verification_level,
            by_agent_client,
            lead_time_avg_minutes: avg_min,
            lead_time_median_minutes: med_min,
            pr_webhook_completed: pr_completed,
            pr_webhook_rate_pct,
            stale_events,
        },
        notes: NoteStats {
            total: note_total,
            by_kind: notes_by_kind,
            open: note_open,
            acked: note_acked,
            expired: note_expired,
            median_ack_minutes: note_med_ack,
        },
        members,
        backups: BackupStats {
            total: b_total,
            running: b_running,
            succeeded: b_succeeded,
            failed: b_failed,
            success_rate_pct: b_rate,
            latest_succeeded_at: b_latest,
        },
    })
}

fn grouped_counts(rows: Vec<(String, i64)>) -> BTreeMap<String, i64> {
    rows.into_iter().collect()
}

pub fn escape_md_cell(raw: &str) -> String {
    let stripped: String = raw
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(
                    c,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::with_capacity(collapsed.len());
    for ch in collapsed.chars() {
        match ch {
            '\\' | '|' | '[' | ']' | '<' | '>' | '`' | '*' | '_' | '~' | '@' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn fmt_opt_f64(v: Option<f64>, suffix: &str) -> String {
    match v {
        Some(x) => format!("{x:.1}{suffix}"),
        None => "-".into(),
    }
}

fn fmt_map(m: &BTreeMap<String, i64>) -> String {
    if m.is_empty() {
        return "-".into();
    }
    m.iter()
        .map(|(k, v)| format!("{}: {v}", escape_md_cell(k)))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn render_markdown(s: &ProjectStats) -> String {
    let window = match s.window_days {
        Some(d) => format!("last {d} days"),
        None => "all time".into(),
    };
    let latest_backup = s
        .backups
        .latest_succeeded_at
        .map(|t| t.to_rfc3339())
        .unwrap_or_else(|| "-".into());

    let mut out = String::new();
    out.push_str(&format!(
        "# Huginn Stats — `{}` ({window})\n\n",
        escape_md_cell(&s.slug)
    ));
    out.push_str(&format!(
        "- **Generated (UTC)**: {}\n- **Context Version**: {} (`{}`)\n- **Active Members**: {}\n\n",
        s.generated_at.to_rfc3339(),
        s.context_version,
        escape_md_cell(&s.recovery_state),
        s.member_count
    ));

    out.push_str("## Tasks\n\n");
    out.push_str(&format!("- **Total**: {}\n", s.tasks.total));
    out.push_str(&format!(
        "- **By Status**: {}\n",
        fmt_map(&s.tasks.by_status)
    ));
    out.push_str(&format!(
        "- **By Verification**: {}\n",
        fmt_map(&s.tasks.by_verification_level)
    ));
    out.push_str(&format!(
        "- **By Agent**: {}\n",
        fmt_map(&s.tasks.by_agent_client)
    ));
    out.push_str(&format!(
        "- **Completion Lead Time**: median {}, avg {}\n",
        fmt_opt_f64(s.tasks.lead_time_median_minutes, "m"),
        fmt_opt_f64(s.tasks.lead_time_avg_minutes, "m")
    ));
    out.push_str(&format!(
        "- **PR Merge Auto-Completed**: {} ({})\n",
        s.tasks.pr_webhook_completed,
        fmt_opt_f64(s.tasks.pr_webhook_rate_pct, "%")
    ));
    out.push_str(&format!(
        "- **STALE Transitions**: {}\n\n",
        s.tasks.stale_events
    ));

    out.push_str("## Team Notes (retained rows; 30-day cleanup applies)\n\n");
    out.push_str(&format!(
        "- **Total**: {} (open: {}, acked/closed: {}, expired: {})\n",
        s.notes.total, s.notes.open, s.notes.acked, s.notes.expired
    ));
    out.push_str(&format!("- **By Kind**: {}\n", fmt_map(&s.notes.by_kind)));
    out.push_str(&format!(
        "- **Median Ack/Close Time**: {}\n\n",
        fmt_opt_f64(s.notes.median_ack_minutes, "m")
    ));

    out.push_str("## Members\n\n");
    out.push_str(
        "| Member | Tasks Started | Tasks Completed | Notes Posted | Notes Acked/Closed |\n",
    );
    out.push_str("| --- | ---: | ---: | ---: | ---: |\n");
    for m in &s.members {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            escape_md_cell(&m.display_name),
            m.tasks_started,
            m.tasks_completed,
            m.notes_posted,
            m.notes_acked
        ));
    }

    out.push_str("\n## Backups (global)\n\n");
    out.push_str(&format!(
        "- **Runs**: {} (success: {}, failed: {}, running: {})\n",
        s.backups.total, s.backups.succeeded, s.backups.failed, s.backups.running
    ));
    out.push_str(&format!(
        "- **Success Rate**: {} (latest success: {})\n",
        fmt_opt_f64(s.backups.success_rate_pct, "%"),
        latest_backup
    ));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_md_cell_sanitizes_control_bidi_and_markdown() {
        let dirty = "Alice|\n[click](https://x)<script>\u{202e}\\x\t`@bob`_*~";
        assert_eq!(
            escape_md_cell(dirty),
            r"Alice\| \[click\](https://x)\<script\> \\x \`\@bob\`\_\*\~"
        );
    }
}
