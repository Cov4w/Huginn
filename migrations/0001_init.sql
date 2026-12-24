-- PostgreSQL 16 / 17 기준

-- 1. projects: 프로젝트 단위 직렬화 락, context_version, server_epoch, recovery_state 관리
CREATE TABLE projects (
    id                      UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    slug                    TEXT NOT NULL UNIQUE CHECK (slug ~ '^[a-z0-9][a-z0-9-]{1,62}[a-z0-9]$'),
    name                    TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
    context_version         BIGINT NOT NULL DEFAULT 0 CHECK (context_version >= 0),
    next_task_seq           BIGINT NOT NULL DEFAULT 1 CHECK (next_task_seq >= 1),
    server_epoch            TEXT NOT NULL,
    recovery_state          TEXT NOT NULL DEFAULT 'NORMAL' CHECK (recovery_state IN ('NORMAL', 'RECONCILING')),
    stale_threshold_hours   INTEGER NOT NULL DEFAULT 24 CHECK (stale_threshold_hours BETWEEN 1 AND 720),
    soft_conflict_patterns  JSONB NOT NULL DEFAULT '[]'::jsonb,
    created_at              TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- 2. members: 팀원 전역 식별자
CREATE TABLE members (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    external_key    TEXT NOT NULL UNIQUE CHECK (char_length(external_key) BETWEEN 1 AND 64),
    display_name    TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 80),
    email           TEXT UNIQUE,
    is_active       BOOLEAN NOT NULL DEFAULT TRUE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP
);

-- 3. project_members: 프로젝트별 RBAC 및 격리 기준
CREATE TABLE project_members (
    project_id      UUID NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    member_id       UUID NOT NULL REFERENCES members(id) ON DELETE RESTRICT,
    role            TEXT NOT NULL CHECK (role IN ('ADMIN', 'MEMBER', 'READONLY')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (project_id, member_id)
);

-- 4. api_credentials: HMAC-SHA256 해시 저장 (정기 백업 시 데이터 제외)
CREATE TABLE api_credentials (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    project_id      UUID NOT NULL,
    member_id       UUID NOT NULL,
    label           TEXT NOT NULL CHECK (char_length(label) BETWEEN 1 AND 80),
    key_prefix      TEXT NOT NULL CHECK (char_length(key_prefix) = 8),
    key_hmac        BYTEA NOT NULL UNIQUE, -- HMAC-SHA256(server_pepper, raw_key)
    expires_at      TIMESTAMPTZ,
    revoked_at      TIMESTAMPTZ,
    last_used_at    TIMESTAMPTZ,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (project_id, member_id) REFERENCES project_members(project_id, member_id) ON DELETE RESTRICT
);
CREATE INDEX idx_api_credentials_lookup ON api_credentials (project_id, member_id) WHERE revoked_at IS NULL;

-- 5. tasks: 작업 상태 및 세대 번호(version) 관리
CREATE TABLE tasks (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    project_id          UUID NOT NULL,
    display_id          TEXT NOT NULL, -- e.g., TASK-0001
    member_id           UUID NOT NULL,
    agent_client        TEXT NOT NULL CHECK (char_length(agent_client) BETWEEN 1 AND 64),
    agent_model         TEXT CHECK (agent_model IS NULL OR char_length(agent_model) <= 64),
    feature_key         TEXT NOT NULL CHECK (feature_key ~ '^[a-z0-9]+(-[a-z0-9]+)*$' AND char_length(feature_key) <= 64),
    feature_title       TEXT NOT NULL CHECK (char_length(feature_title) BETWEEN 1 AND 120),
    status              TEXT NOT NULL CHECK (status IN ('IN_PROGRESS', 'PAUSED', 'STALE', 'COMPLETED', 'CANCELLED')),
    version             BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    verification_level  TEXT NOT NULL DEFAULT 'UNVERIFIED' CHECK (verification_level IN ('UNVERIFIED', 'SELF_REPORTED', 'COMMIT_VERIFIED', 'TEST_VERIFIED')),
    pr_merged           BOOLEAN NOT NULL DEFAULT FALSE,
    git_repository      TEXT,
    git_branch          TEXT,
    commit_hash         TEXT CHECK (commit_hash IS NULL OR commit_hash ~ '^[0-9a-f]{7,64}$'),
    summary             TEXT CHECK (summary IS NULL OR char_length(summary) <= 300),
    changed_files       JSONB NOT NULL DEFAULT '[]'::jsonb,
    test_result         JSONB,
    termination_reason  TEXT CHECK (termination_reason IS NULL OR termination_reason IN ('USER_CANCEL', 'FAILED', 'RECLAIMED_STALE')),
    cancel_reason       TEXT CHECK (cancel_reason IS NULL OR char_length(cancel_reason) <= 200),
    started_at          TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_heartbeat_at   TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    completed_at        TIMESTAMPTZ,
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (project_id, id),          -- 복합 FK 참조용
    UNIQUE (project_id, display_id),
    FOREIGN KEY (project_id, member_id) REFERENCES project_members(project_id, member_id) ON DELETE RESTRICT
);

-- 동일 작업(feature_key) 중복 차단: STALE 포함 모든 활성 예약 상태 제약!
CREATE UNIQUE INDEX uq_tasks_active_feature
    ON tasks (project_id, feature_key)
    WHERE status IN ('IN_PROGRESS', 'PAUSED', 'STALE');

CREATE INDEX idx_tasks_project_status_updated
    ON tasks (project_id, status, updated_at DESC, id DESC);

CREATE INDEX idx_tasks_stale_scan
    ON tasks (status, last_heartbeat_at)
    WHERE status IN ('IN_PROGRESS', 'PAUSED');

-- 6. task_scopes: COLLATE "C" 적용으로 조상/하위 경로 B-tree 범위 스캔 보장
CREATE TABLE task_scopes (
    id                  UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    project_id          UUID NOT NULL,
    task_id             UUID NOT NULL,
    scope_type          TEXT NOT NULL CHECK (scope_type IN ('PATH', 'MODULE', 'API')),
    normalized_path     TEXT COLLATE "C" NOT NULL CHECK (char_length(normalized_path) BETWEEN 1 AND 256),
    is_active           BOOLEAN NOT NULL DEFAULT TRUE,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (project_id, task_id, scope_type, normalized_path),
    FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id) ON DELETE CASCADE
);

-- 경로 충돌 검사 핵심 인덱스 (COLLATE "C" + partial active)
CREATE INDEX idx_task_scopes_active_path_c
    ON task_scopes (project_id, normalized_path COLLATE "C")
    WHERE scope_type = 'PATH' AND is_active = TRUE;

CREATE INDEX idx_task_scopes_active_nonpath
    ON task_scopes (project_id, scope_type, normalized_path COLLATE "C")
    WHERE scope_type IN ('MODULE', 'API') AND is_active = TRUE;

-- 7. task_events: 불변 변경 이력 및 감사 로그 (DELETE/UPDATE 금지)
CREATE TABLE task_events (
    id                  BIGSERIAL PRIMARY KEY,
    project_id          UUID NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    task_id             UUID,
    actor_member_id     UUID NOT NULL,
    FOREIGN KEY (project_id, actor_member_id) REFERENCES project_members(project_id, member_id) ON DELETE RESTRICT,
    event_type          TEXT NOT NULL,
    context_version     BIGINT NOT NULL,
    payload             JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    FOREIGN KEY (project_id, task_id) REFERENCES tasks(project_id, id) ON DELETE RESTRICT
);
CREATE INDEX idx_task_events_project_ver ON task_events (project_id, context_version DESC);

-- 8. idempotency_keys: 쓰기 멱등성 보장 (24h 이후 배치 정리)
CREATE TABLE idempotency_keys (
    project_id          UUID NOT NULL,
    member_id           UUID NOT NULL,
    key                 TEXT NOT NULL CHECK (char_length(key) BETWEEN 8 AND 128),
    request_hash        BYTEA NOT NULL,
    response_status     SMALLINT NOT NULL,
    response_body       JSONB NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT CURRENT_TIMESTAMP,
    PRIMARY KEY (project_id, member_id, key),
    FOREIGN KEY (project_id, member_id) REFERENCES project_members(project_id, member_id) ON DELETE RESTRICT
);
CREATE INDEX idx_idempotency_created ON idempotency_keys (created_at);

-- 9. backup_history: 3시간 백업 성공/실패 감사 이력
CREATE TABLE backup_history (
    id                      UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    backup_id               TEXT NOT NULL UNIQUE,
    started_at              TIMESTAMPTZ NOT NULL,
    completed_at            TIMESTAMPTZ,
    status                  TEXT NOT NULL CHECK (status IN ('RUNNING', 'SUCCESS', 'FAILED')),
    context_versions        JSONB NOT NULL DEFAULT '{}'::jsonb,
    size_bytes              BIGINT,
    sha256                  TEXT,
    storage_uri             TEXT,
    error_message           TEXT
);
CREATE INDEX idx_backup_history_started ON backup_history (started_at DESC);
