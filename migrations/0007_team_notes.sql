-- Dedicated team_notes table for lightweight async handoffs, shares, and notices.
-- Strictly additive: does not alter projects, tasks, task_scopes, or task_events.
CREATE TABLE team_notes (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    project_id UUID NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    author_member_id UUID NOT NULL,
    target_member_id UUID,
    kind TEXT NOT NULL CHECK (kind IN ('REQUEST', 'SHARE', 'NOTICE')),
    title TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 120),
    body TEXT NOT NULL CHECK (char_length(body) BETWEEN 1 AND 500),
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at TIMESTAMPTZ NOT NULL CHECK (expires_at > created_at),
    acked_at TIMESTAMPTZ,
    acked_by_member_id UUID,
    CONSTRAINT fk_team_notes_author
        FOREIGN KEY (project_id, author_member_id) REFERENCES project_members(project_id, member_id),
    CONSTRAINT fk_team_notes_target
        FOREIGN KEY (project_id, target_member_id) REFERENCES project_members(project_id, member_id),
    CONSTRAINT fk_team_notes_acked_by
        FOREIGN KEY (project_id, acked_by_member_id) REFERENCES project_members(project_id, member_id),
    CONSTRAINT chk_team_notes_ack_pair
        CHECK ((acked_at IS NULL) = (acked_by_member_id IS NULL))
);

CREATE INDEX idx_team_notes_open
    ON team_notes (project_id, created_at DESC, id DESC)
    WHERE acked_at IS NULL;

CREATE INDEX idx_team_notes_author_open
    ON team_notes (project_id, author_member_id, expires_at)
    WHERE acked_at IS NULL;
