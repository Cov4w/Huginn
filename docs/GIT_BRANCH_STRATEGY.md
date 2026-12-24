# Git 브랜치 전략 (Team Context Relay Server)

본 문서는 TCRS 프로젝트(소규모 개발팀 3~8명 기준)의 Git 브랜치 운영 규칙, TCRS 작업 생명주기와의 연동, 커밋 및 릴리스 절차를 정의합니다.

---

## 1. 전략 선정: Trunk-Based Development (경량 변형)

- **채택 이유**:
  - 초기 MVP 개발(Phase 0~4)에서 빠른 통합과 짧은 피드백 루프 확보
  - TCRS의 핵심 목표인 "사전 작업 예약 및 범위 충돌 방지"는 단기 기능 브랜치(1~3일 수명)와 가장 궁합이 높음
  - GitFlow의 `develop`/`release` 장기 브랜치 유지 비용과 병합 충돌 제거
- **대안 미채택 사유**:
  - **GitFlow**: 소규모 팀·단일 서버 배포 모델에 불필요한 브랜치 오버헤드 발생
  - **Direct Push to `main`**: 코드 리뷰 및 CI 검증 우회 위험, 장애 롤백 단위 불명확

---

## 2. 브랜치 구조 및 네이밍 규칙

| 브랜치 패턴 | 용도 | 생성 기준 | 병합 대상 | 수명 | 보호 여부 |
|---|---|---|---|---|---|
| `main` | 항상 배포·빌드 가능한 안정 브랜치 | 초기 생성 | - | 영구 | 보호 (직접 Push 금지, PR + CI 필수) |
| `feat/<task-id>-<slug>` | 신규 기능 개발 | `main` | `main` | 단기 (1~3일) | 비보호 (병합 후 삭제) |
| `fix/<task-id>-<slug>` | 버그 수정 | `main` | `main` | 단기 (당일~2일) | 비보호 (병합 후 삭제) |
| `refactor/<task-id>-<slug>` | 기능 변경 없는 구조 개선 | `main` | `main` | 단기 | 비보호 (병합 후 삭제) |
| `docs/<slug>` | 설계서, README, AGENTS.md 수정 | `main` | `main` | 단기 | 비보호 (병합 후 삭제) |
| `chore/<slug>` | 빌드, CI, 의존성, Docker 설정 | `main` | `main` | 단기 | 비보호 (병합 후 삭제) |
| `hotfix/<issue>-<slug>` | 운영 긴급 장애 패치 | `main` (또는 릴리스 태그) | `main` | 즉시 | 비보호 (병합 후 삭제) |

- 예시: `feat/task-014-scope-conflict-check`, `fix/task-029-stale-version-guard`
- `<task-id>`는 TCRS `start_task()`에서 발급된 식별자 또는 이슈 번호를 사용하여 **TCRS 작업 ↔ Git 브랜치 ↔ PR** 간 추적성을 확보합니다.

---

## 3. TCRS 작업 생명주기와 Git 워크플로우 연동

```mermaid
flowchart LR
    A["1. TCRS get_context & start_task"] --> B["2. git checkout -b feat/TASK-XXX-slug"]
    B --> C["3. 등록된 scope 내 코드 구현 및 로컬 테스트"]
    C --> D["4. git commit & git push"]
    D --> E["5. TCRS complete_task (branch, commit_hash, test_result)"]
    E --> F["6. PR 생성 및 코드 리뷰 + CI 통과"]
    F --> G["7. main Squash Merge 및 브랜치 삭제"]
```

- **중요 구분**: 5단계 `complete_task()`는 **개발 완료(Dev Complete)**를 의미하며, 7단계 **PR Merge 완료**와 동일하지 않습니다.
- 브랜치 작업 중 `main`이 앞서 나간 경우 `git rebase origin/main`을 권장하며, 충돌 해결 과정에서 기존 예약 `scope` 외 파일 수정이 필요하면 TCRS `update_task()`로 범위를 먼저 확장합니다.

---

## 4. 커밋 메시지 규칙

저장소 전역 커밋 컨벤션을 따릅니다.

- 형식: `<타입>: <한글 요약>` (제목 끝 마침표 금지)
- 허용 타입: `feat`, `fix`, `docs`, `style`, `refactor`, `test`, `chore`, `perf`
- 상세 설명 필요 시 한 줄 띄우고 `- ` 불릿 포인트로 핵심 내용 작성

예시:
```text
feat: 프로젝트 단위 FOR NO KEY UPDATE 기반 작업 예약 동시성 제어 구현

- projects 행 락 획득 후 조상·하위 경로 충돌 검사 분리 실행
- task_scopes COLLATE C B-tree 인덱스 마이그레이션 추가
```

---

## 5. PR, 병합, 릴리스 및 롤백 규칙

- **PR 머지 방식**: **Squash and Merge** 기본 채택 (`main` 커밋 히스토리를 작업 단위로 선형 유지).
- **필수 CI 게이트 (`main` 보호 규칙)**:
  1. `cargo fmt --check`
  2. `cargo clippy --all-targets -- -D warnings`
  3. `cargo test` (Unit + PostgreSQL Integration Test)
  4. `sqlx` 마이그레이션 및 스키마 검증
  5. 최소 1명 이상 코드 리뷰 승인 (1인 운영/긴급 핫픽스 예외는 사전 합의)
- **버전 태깅**: Semantic Versioning (`v0.1.0`, `v0.2.0`, `v1.0.0`)을 `main` 커밋에 Annotated Tag로 부여 (`git tag -a v0.1.0 -m "..."`).
- **롤백 정책**: `main`의 문제 커밋은 `git revert`로 되돌리며, `main`에 대한 `git push --force`는 엄격히 금지합니다. DB 스키마 변경이 포함된 배포는 Forward-fix 또는 백업 복구 런북을 따릅니다.
