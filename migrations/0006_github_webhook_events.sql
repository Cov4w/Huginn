-- Allow system-initiated TASK_COMPLETED audit events specifically for GitHub PR merge webhooks
-- (actor_member_id IS NULL AND payload->>'source' = 'github_pr_merge').
-- Use IS TRUE so missing/NULL payload->>'source' cannot pass CHECK as SQL UNKNOWN.
ALTER TABLE task_events DROP CONSTRAINT chk_task_events_actor;
ALTER TABLE task_events
    ADD CONSTRAINT chk_task_events_actor
    CHECK (
        actor_member_id IS NOT NULL
        OR event_type IN ('TASK_STALE', 'RECOVERY_STATE_CHANGED')
        OR (
            event_type = 'TASK_COMPLETED'
            AND (payload->>'source' = 'github_pr_merge') IS TRUE
        )
    );
