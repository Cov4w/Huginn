-- Allow system-initiated audit events (TASK_STALE only) while keeping the
-- composite (project_id, actor_member_id) FK enforced for all non-null actors.
ALTER TABLE task_events ALTER COLUMN actor_member_id DROP NOT NULL;
ALTER TABLE task_events
    ADD CONSTRAINT chk_task_events_actor
    CHECK (actor_member_id IS NOT NULL OR event_type = 'TASK_STALE');
