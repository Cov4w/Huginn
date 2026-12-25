-- Extend system audit event CHECK to also allow CLI-initiated RECOVERY_STATE_CHANGED
-- events (actor_member_id IS NULL) while keeping member events strictly bound by composite FK.
ALTER TABLE task_events DROP CONSTRAINT chk_task_events_actor;
ALTER TABLE task_events
    ADD CONSTRAINT chk_task_events_actor
    CHECK (
        actor_member_id IS NOT NULL
        OR event_type IN ('TASK_STALE', 'RECOVERY_STATE_CHANGED')
    );
