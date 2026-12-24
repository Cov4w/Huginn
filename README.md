# Huginn

여러 개발자가 같은 저장소에서 AI 코딩 도구를 쓸 때, 누가 어느 경로를 수정하고 있는지 공유하는 서버입니다. 개발을 시작하기 전에 변경 범위를 등록하고 겹치는 작업을 확인합니다.

## 사용 예시

1. Codex가 `get_context`로 프로젝트의 진행 중인 작업을 조회합니다.
2. 로그인 기능을 담당한 개발자가 `start_task`로 `src/auth`를 예약합니다.
3. 다른 개발자가 `src/auth/login.rs`를 예약하려 하면 기존 작업과의 충돌을 확인할 수 있습니다.

## 개발 단계

현재 Phase 0에서 Codex CLI와 Streamable HTTP MCP 연결을 검증합니다. 첫 구현은 메모리에만 작업을 저장하므로 재시작하면 예약이 사라집니다. 실제 팀의 작업 관리에는 아직 사용하지 마세요.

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
