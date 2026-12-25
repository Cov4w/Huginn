# Huginn

여러 개발자가 같은 저장소에서 AI 코딩 도구를 쓸 때, 누가 어느 경로를 수정하고 있는지 공유하는 서버입니다. 개발을 시작하기 전에 변경 범위를 등록하고 겹치는 작업을 확인합니다.

## 사용 예시

1. Codex가 `get_context`로 프로젝트의 진행 중인 작업을 조회합니다.
2. 로그인 기능을 담당한 개발자가 `start_task`로 `src/auth`를 예약합니다.
3. 다른 개발자가 `src/auth/login.rs`를 예약하려 하면 기존 작업과의 충돌을 확인할 수 있습니다.

## 개발 단계

Phase 0에서 Codex CLI와 Streamable HTTP MCP 연결을 검증했습니다. Phase 1 첫 단계에서 서버 시작 시 PostgreSQL 스키마를 적용하고 `/ready`로 DB 연결을 점검합니다. 작업 등록과 조회는 아직 메모리를 사용하므로 재시작하면 예약이 사라집니다. 실제 팀의 작업 관리에는 아직 사용하지 마세요.

| 단계 | 목표 |
| --- | --- |
| 0 | Rust 워크스페이스와 Codex MCP 연결 검증 |
| 1 | PostgreSQL 영속화와 MCP·REST 공통 작업 관리 |
| 2 | 동시 예약 제어, 권한 검사, 감사 기록 |
| 3 | 정기 백업과 장애 복구 |
| 4 | 부하 및 이기종 클라이언트 검증과 운영 배포 |

운영 대상은 `cova_linux`입니다. Docker Compose에서 Rust 서버, PostgreSQL, 백업 워커를 운영할 예정입니다.

## 프로젝트 문서

- [아키텍처 및 수용 기준](docs/TCRS_Architecture_Spec_v1.0.md)
- [에이전트 협업 규칙](AGENTS.md)
- [브랜치와 코드 리뷰 절차](docs/GIT_BRANCH_STRATEGY.md)

## Docker Compose 실행

최초 실행 전에 저장소 루트의 `.env`에 `POSTGRES_PASSWORD`를 설정합니다. 아래 명령은 새 파일만 만듭니다. 기존 파일이 있다면 URL에 안전한 임의의 16진수 비밀번호를 직접 추가하세요. 초기화한 볼륨을 재사용할 때는 기존 비밀번호를 유지합니다.

```sh
(umask 077; set -C; printf 'POSTGRES_PASSWORD=%s\n' "$(openssl rand -hex 32)" > .env)
```

PostgreSQL 포트는 호스트에 게시하지 않습니다. 서버가 시작되면 다음 순서로 확인합니다.

```sh
docker compose up -d --build
curl -fsS http://127.0.0.1:18765/ready
codex mcp add huginn --url http://127.0.0.1:18765/mcp
```

다른 컴퓨터에서 Codex를 쓴다면 그 컴퓨터에서 먼저 `ssh -N -L 18765:127.0.0.1:18765 사용자@서버`를 열고 위의 마지막 명령을 실행합니다. 인증을 구현하기 전까지 포트는 서버 루프백에만 게시합니다. 테스트 데이터만 사용하세요.

새 Codex 세션에서 `get_context`를 빈 인자로 호출한 뒤 아래 인자로 `start_task`를 호출합니다.

```json
{
  "feature_key": "login",
  "feature_title": "로그인 구현",
  "agent_client": "codex",
  "idempotency_key": "login-request-001",
  "scope": [{"type": "PATH", "path": "src/auth"}]
}
```

같은 인자로 재시도하면 동일한 작업 ID가 반환됩니다. 다른 키와 기능명으로 하위 경로를 예약하면 `SCOPE_OVERLAP` 오류가 발생합니다. 현재는 기본 프로젝트 `project-tcrs-main` 하나와 상대 경로만 지원합니다. 작업은 최대 100건이며 서버 재시작 시 모두 초기화됩니다.

## 로컬 개발

Rust 1.94 이상에서 별도 PostgreSQL 17 테스트 DB의 연결 문자열을 `DATABASE_URL`에 설정합니다. 통합 테스트와 서버 기동 시 해당 DB에 마이그레이션이 적용됩니다. 같은 포트의 Compose 서비스와 동시에 실행하지 마세요.

```sh
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace -- --include-ignored
cargo run --locked -p context-server
```
