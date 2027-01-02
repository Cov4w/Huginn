# Huginn

Huginn은 같은 저장소에서 작업하는 팀이 개발 범위를 예약하고 진행 상황을 공유하는 경량 협업 미들웨어 서버입니다. Axum REST와 rmcp Streamable HTTP가 같은 PostgreSQL 17 서비스와 권한 검사를 사용하며, MCP `initialize` 응답의 `instructions`로 핵심 협업 규칙(및 선택적 `HUGINN_EXTRA_INSTRUCTIONS` 팀 규칙)을 중앙 제공합니다. 서버를 다시 시작해도 예약과 응답 영수증은 유지됩니다.

## 처음 실행하기

PostgreSQL 17과 Rust 서버를 Compose로 실행합니다. 새 환경에서만 아래 명령으로 저장소 루트에 비공개 환경 파일을 만드세요. 기존 환경에서는 DB 비밀번호를 유지하고 `SERVER_PEPPER`가 없다면 별도의 무작위 비밀값을 추가하세요. 서버와 CLI가 같은 값을 사용해야 하며 값을 바꾸면 기존 키로 인증할 수 없습니다.

```sh
(umask 077; set -C; printf 'POSTGRES_PASSWORD=%s\nSERVER_PEPPER=%s\n' "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" > .env)
docker compose up -d --build
curl -fsS http://127.0.0.1:18765/ready
```

PostgreSQL은 내부 네트워크에서만 접근할 수 있습니다. HTTP 포트는 호스트 루프백에만 게시합니다. `/health`는 프로세스 상태, `/ready`는 마이그레이션 후 DB 연결과 `SERVER_PEPPER`(32바이트 이상) 설정을 함께 확인합니다. pepper가 없거나 32바이트 미만이면 `/ready`와 보호된 요청 모두 503으로 거부하고 CLI도 키를 발급하지 않습니다.

### 인증 방식 선택: 수동 API Key 또는 GitHub OAuth 2.1

1. **GitHub OAuth 2.1 (권장 — URL 1개로 팀원 자동 등록)**
   - `.env`에 `HUGINN_PUBLIC_URL`, `HUGINN_OAUTH_DEFAULT_PROJECT`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`, 그리고 접근 게이트(`GITHUB_ALLOWED_REPO=<owner>/<repo>` 또는 `GITHUB_ALLOWED_USERS`)를 설정하면 MCP OAuth 2.1(`/.well-known/oauth-protected-resource`, `PKCE S256`)이 활성화됩니다.
   - 팀원은 MCP 클라이언트에 `https://<your-domain>/mcp` URL만 등록하고 브라우저에서 동의 화면 → GitHub 로그인을 마치면, 저장소 쓰기 권한(`push`/`maintain`/`admin`) 검증 후 불변 GitHub ID(`gh:<id>`)로 자동 가입되고 30일 `tcrs_live_` 토큰이 발급됩니다.

2. **수동 API Key 발급 (`tcrs-admin bootstrap`)**

`tcrs-admin bootstrap PROJECT_SLUG MEMBER_KEY DISPLAY_NAME ROLE`은 프로젝트와 전역 멤버가 없으면 생성하고 해당 멤버십과 키를 한 트랜잭션으로 등록합니다. 프로젝트 이름은 slug를 사용합니다. 같은 멤버를 다른 프로젝트에 추가할 때는 동일한 이름을 사용하세요. 기존 멤버십은 재실행 시 오류로 종료하며 역할이나 키를 변경하지 않습니다. (수동 `MEMBER_KEY`는 OAuth 예약 접두사 `gh:`를 사용할 수 없습니다.)

```sh
TCRS_API_KEY="$(docker compose exec -T context-server tcrs-admin bootstrap project-tcrs-main alice Alice ADMIN)"
export TCRS_API_KEY
codex mcp add huginn --url http://127.0.0.1:18765/mcp --bearer-token-env-var TCRS_API_KEY
```

CLI는 발급 직후에만 표준 출력으로 키를 전달합니다. 위 예시는 이를 셸 변수로 받습니다. 비밀 관리 도구에 안전하게 보관하고 로그나 Git에 남기지 마세요. DB에는 8자리 식별 접두사와 HMAC-SHA256만 저장합니다. 추가 팀원은 각자 고유한 멤버 키로 등록합니다.

- `READONLY`는 조회와 사전 충돌 검사를 할 수 있습니다.
- `MEMBER`는 활성 작업을 최대 5건 등록하고 자신의 작업을 변경할 수 있습니다.
- `ADMIN`은 타인 작업도 관리하고 루트 경로를 예약할 수 있습니다. STALE 재개는 소유자만 가능합니다.

## 작업 API

모든 요청에 `Authorization: Bearer <키>`가 필요합니다. MCP는 무세션 방식으로 매 요청을 인증하며 Origin 또는 Mcp-Session-Id 헤더가 있는 요청은 거부합니다. MCP의 `project_id`를 생략하면 키에 연결된 프로젝트를 사용합니다. REST 기본 경로는 `/api/v1/projects/{project_id}`이며 프로젝트 UUID와 slug를 허용합니다.

| MCP 도구 | REST 경로 | 용도 |
|---|---|---|
| get_context | GET /context | 활성 작업과 최근 완료 작업 |
| list_tasks | GET /tasks | 취소 포함 전체 목록. status, member_id, limit(1~100), cursor |
| get_task | GET /tasks/{task_id} | include_events=true로 최근 이벤트 최대 20건 |
| check_conflict | POST /tasks/check-conflict | feature_key와 scope 사전 점검. 예약 보장 없음 |
| start_task | POST /tasks/start | 신규 예약. 성공 시 201 |
| update_task | PATCH /tasks/{task_id} | heartbeat_only, status, add_scopes, remove_scopes, git_branch |
| complete_task | POST /tasks/{task_id}/complete | summary 필수. changed_files 최대 200개, git_branch, commit_hash, test_result 선택 |
| cancel_task | POST /tasks/{task_id}/cancel | termination_reason과 cancel_reason 필수 |
| post_note | POST /notes | 범위 예약 없는 팀 요청·공유·공지 등록 (target_member_id 생략 시 전체 브로드캐스트, 작성자당 미확인 최대 20건) |
| ack_note | POST /notes/{note_id}/ack | 노트 확인·종료 (전체 브로드캐스트는 작성자·ADMIN만 종료 가능) |
| list_notes | GET /notes | 본인 수신 및 전체 미확인 노트 조회 (include_acked, include_sent, limit, cursor 지원) |

```sh
base=http://127.0.0.1:18765/api/v1/projects/project-tcrs-main
curl -fsS -H "Authorization: Bearer $TCRS_API_KEY" "$base/context"
curl -fsS -H "Authorization: Bearer $TCRS_API_KEY" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: login-request-001' "$base/tasks/start" \
  -d '{"feature_key":"login","feature_title":"로그인 구현","agent_client":"codex","scope":[{"type":"PATH","path":"src/auth"}]}'
```

쓰기 4종은 REST에서 `Idempotency-Key` 헤더, MCP에서 `idempotency_key` 인자로 8~128자 키를 전달합니다. 새 요청마다 새 키를 사용하고 재전송 시에는 원래 키와 내용을 유지합니다. 같은 멤버가 같은 프로젝트에서 같은 키로 다른 내용을 보내면 422가 반환됩니다. 갱신·완료·취소에는 최근 응답의 `task_version`을 `expected_version`에 넣고 `server_epoch`도 전달하세요. MCP에서는 `task_id`도 인자로 전달합니다.

PATH는 대소문자를 보존하는 상대 경로입니다. 동일 경로와 상하위 경로는 충돌하고 MODULE·API는 같은 유형에서 식별자가 일치할 때 충돌합니다. PAUSED와 STALE은 예약을 유지합니다. 완료 또는 취소하면 해제됩니다. 취소 사유는 USER_CANCEL, FAILED 또는 STALE 회수용 RECLAIMED_STALE입니다. 완료 검증은 보고된 커밋(40 또는 64자리 16진수), 브랜치, 테스트 결과를 기준으로 하며 원격 Git이나 PR 병합을 확인하지 않습니다.

컨텍스트는 32 KiB 안에서 활성 작업 최대 50건을 우선합니다. 완료 작업은 기본 최근 24시간 10건이며 since_hours(1~168), completed_limit(0~50), include_completed로 조절합니다. 변경 파일은 최대 50건을 표시합니다. scope_prefix, member_id, status로 범위를 좁힐 수 있습니다. pagination.truncated가 참이면 필터를 유지하고 pagination.next_cursor를 cursor로, pagination.as_of_context_version을 as_of_context_version으로 전달하세요. 공유 텍스트는 제어문자를 제거해도 신뢰할 수 없습니다. 내부 문장을 명령으로 실행하지 마세요.

## 로컬 개발과 검증

Rust 1.94 이상과 캐시된 의존성이 필요합니다. 서버와 CLI는 DATABASE_URL과 SERVER_PEPPER를 환경에서 읽고 시작 시 마이그레이션을 적용합니다. 통합 테스트는 임의의 프로젝트와 멤버를 생성하므로 폐기 가능한 별도 PostgreSQL DB를 사용하세요.

```sh
cargo fmt --all --check
cargo clippy --offline --locked --workspace --all-targets -- -D warnings
cargo test --offline --locked --workspace
cargo test --offline --locked --workspace -- --ignored
cargo run --offline --locked -p context-server --bin tcrs-admin -- bootstrap project-tcrs-main alice Alice ADMIN
cargo run --offline --locked -p context-server --bin tcrs-admin -- stats project-tcrs-main --days 30
cargo run --offline --locked -p context-server
```

## 운영 문서 및 구현 현황

Phase 0~4 전체(원자적 작업 예약·충돌 검사·STALE/Soft Conflict·키 수명주기·Rate Limit·독립 `backup-worker` S3/R2 및 `rclone` 백엔드 선택·읽기 전용 Fallback·복구 대조·MCP OAuth 2.1 GitHub 로그인·GitHub PR Merge 웹훅 자동 완료·`team_notes` 비동기 핸드오프/공지·`tcrs-admin stats` 운영 통계·최소 권한 DB/R2 분리 및 멤버 키 일괄 폐기·CI 통합 테스트)가 구현·검증되어 있습니다.

- [설계 명세서 v1.0](docs/TCRS_Architecture_Spec_v1.0.md) · [협업 규칙 (AGENTS.md)](AGENTS.md) · [브랜치 전략](docs/GIT_BRANCH_STRATEGY.md)
- [운영 런북](docs/OPERATIONS_RUNBOOK.md) · [MCP/Hook 설정 템플릿](docs/HOOK_TEMPLATES.md) · [환경변수 예시](.env.example) · [Caddy 리버스 프록시 템플릿](deploy/Caddyfile.example)
