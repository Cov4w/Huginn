# Team Context Relay Server (TCRS) 시스템 아키텍처 및 상세 설계 명세서 v1.0

| 항목 | 내용 |
|---|---|
| **문서 버전** | v1.0 (Orca 멀티에이전트 2라운드 설계 검증 완료) |
| **작성일** | 2026-12-25 |
| **프로젝트명** | Team Context Relay Server (TCRS, 가칭) |
| **대상 독자** | 백엔드(Rust) 개발자, 인프라/운영 담당자, AI Agent 연동 담당자 |
| **관련 문서** | [AGENTS.md](file:///Users/cov4/orca/workspaces/Huginn/main/AGENTS.md), [GIT_BRANCH_STRATEGY.md](file:///Users/cov4/orca/workspaces/Huginn/main/docs/GIT_BRANCH_STRATEGY.md) |

> **문서 표기 규약**
> - **[확정 요구사항]**: 프로젝트 기획에서 고정된 필수 요구사항
> - **[설계 제안]**: 요구사항 충족을 위해 본 명세서가 채택한 구체 설계안
> - **[설계 가정]**: 미확정 수치를 현실적 범위로 가정한 기준값 (검증 대상)
> - **[미확정 사항]**: 구현 착수 전 또는 Phase 0 PoC에서 최종 결정할 항목
> - **우선순위**: **P0** (MVP 필수·차단 기준), **P1** (MVP 권장·안정화), **P2** (Phase 5 선택적 확장)

---

## 1. Executive Summary

**Team Context Relay Server (TCRS)**는 서로 다른 AI 개발 환경(Claude Code, OpenAI Codex CLI, Gemini CLI, Cursor, Ollama/Local LLM 등)을 사용하는 팀 개발자들이 **코드 작성 이전의 개발 의도(시작)**와 **코드 작성 이후의 개발 결과(완료)**를 중앙 중계 서버를 통해 자동으로 공유하여 **중복 개발과 개발 범위 충돌을 예방**하는 경량 AI 협업 미들웨어다.

### 핵심 아키텍처 요약

- **팀 접속 주소** — Huginn 운영용 도메인을 구매해 팀원에게 공통 HTTPS 주소(예시 `https://huginn.example.com/mcp`)를 제공한다. 팀원은 Tailscale을 설치하지 않고 각자의 API Key로 접속한다. 운영자 관리 경로는 Tailscale로 분리한다(§21.2).
1. **경량 Modular Monolith**: 단일 Rust 바이너리(`context-server`, `Tokio` + `Axum` + `rmcp`)가 MCP(Streamable HTTP)와 REST API를 동일한 `Application Service` 계층으로 제공하며, 운영상 독립된 `backup-worker`가 3시간 주기로 PostgreSQL 백업과 JSON 스냅샷을 S3 호환 오브젝트 스토리지(1순위 Cloudflare R2, 2순위 Backblaze B2)에 업로드한다.
2. **원자적 작업 예약과 결정론적 충돌 방지**: PostgreSQL `READ COMMITTED` 트랜잭션에서 `projects` 행에 `FOR NO KEY UPDATE` 락을 선행 획득한 뒤, `feature_key` 부분 유일 인덱스(`IN_PROGRESS`, `PAUSED`, `STALE` 포함)와 `task_scopes`의 `COLLATE "C"` B-tree 인덱스 기반 조상(`ANY`)·하위(`[p/, p0)`) 경로 충돌 검사를 원자적으로 수행한다.
3. **명시적 신뢰 경계(Trust Boundary) 및 보안**: LLM이 전달한 `member_id`를 신뢰하지 않고 256-bit API Key의 `HMAC-SHA256` 인증 신원으로 소유권을 판별한다. 복합 FK로 프로젝트 간 데이터 격리를 DB 레벨에서 강제하며, 공유 컨텍스트의 자유 텍스트는 Prompt Injection 방어를 위해 비신뢰 데이터로 명시·정제한다.
4. **현실적 장애 대응과 복구 일관성**: `pg_export_snapshot()` 트랜잭션 유지로 DB Dump와 JSON 스냅샷의 논리 시점을 일치시킨다. 서버 장애 시 정상 시점에 갱신된 프로젝트별 단기 Presigned URL로 읽기 전용 Fallback을 제공하되 신규 예약을 금지한다. 복구 시에는 구 서버를 격리한 뒤 새 `server_epoch`와 `RECONCILING` 상태로 전환하여 누락된 로컬 시작 영수증을 대조한 뒤 정상화한다.

---

## 2. 프로젝트 개요

- **프로젝트명**: Team Context Relay Server (TCRS, 가칭)
- **프로젝트 정의**: [확정 요구사항] 개별 개발자의 독립적인 LLM 및 AI Agent 환경을 유지하면서, 팀 프로젝트의 개발 의도·작업 상태·개발 결과를 중앙 중계 서버로 자동 공유하는 경량 AI 협업 미들웨어.
- **개념적 확장**: 개인 단위의 Orca, Obsidian, `AGENTS.md` 공유 컨텍스트 개념을 팀 단위 공유 상태 인프라로 확장한다.
- **중앙 서버의 책임 경계**:
  - **담당함**: 공유 상태 관리(Single Source of Truth), 원자적 작업 예약, 결정론적 충돌 검사, 데이터 영속성, 최소 컨텍스트 제공, 인증·권한·감사 로그, 장애 복구 지원.
  - **담당하지 않음**: 중앙 LLM 추론, 코드 생성, 멀티 에이전트 자동 오케스트레이션, 자동 코드 병합, GitHub 완전 대체.

---

## 3. 문제 정의

현대 팀 개발 환경에서는 개발자마다 Claude Code, Codex CLI, Gemini CLI, Cursor, Ollama 등 이기종 AI 도구를 독립적으로 사용한다. 기존 Git 협업은 커밋·PR 이후의 **결과**만 공유하므로 코드 작성 이전·진행 중 단계에서 다음 문제가 반복된다.

| 문제 영역 | 구체적 현상 | 비즈니스/개발 영향 |
|---|---|---|
| **중복 개발** | 개발자 A와 B의 AI Agent가 동일 기능(`Login API`)을 동시에 구현 | 인력·토큰 비용 낭비, 대규모 코드 폐기 |
| **범위 충돌** | 서로 다른 기능이 동일 파일/모듈(`backend/auth/service`)을 동시 수정 | 잦은 Merge Conflict, 회귀 버그 증가 |
| **재개발** | 이미 완료되었으나 아직 `main`에 머지되지 않은 기능을 타 팀원이 재구현 | 일정 지연 및 아키텍처 불일치 |
| **맥락 단절** | LLM 세션 교체·강제 종료·이기종 도구 전환 시 프로젝트 진행 현황 손실 | 반복적인 수동 프롬프트 설명 비용 발생 |
| **비표준 협업** | 도구별 지침 파일(`CLAUDE.md`, `.cursorrules` 등) 파편화 | 팀 협업 규칙 불일치 및 유지보수 악화 |

---

## 4. 프로젝트 목표

1. **두 핵심 기록 시점 정착**: [확정 요구사항] **개발 시작 시점(`start_task`)**과 **개발 완료 시점(`complete_task`)**을 이벤트 기반 기록의 중심축으로 삼는다.
2. **이기종 AI 상호운용성**: 특정 LLM 벤더나 IDE에 종속되지 않고 MCP(Streamable HTTP / STDIO 어댑터) 및 REST API로 동일한 협업 프로토콜을 제공한다.
3. **원자적 중복·충돌 예방**: 동시 다발적 작업 등록 시 Race Condition 없이 단일 승자만 예약을 획득하도록 서버 레벨에서 보장한다.
4. **최소 컨텍스트 전달**: 전체 이력을 덤프하지 않고 현재 활성 작업과 최근 완료 요약만 예산(Token/Byte Budget) 내에서 제공한다.
5. **경량성 및 장애 복원력**: 소규모 팀이 Docker Compose만으로 운영할 수 있는 단순한 인프라를 유지하면서 3시간 주기 클라우드 백업, 읽기 전용 Fallback, 복구 후 상태 재검증을 제공한다.

---

## 5. 프로젝트 범위

### 5.1 MVP 포함 범위 (P0 / P1)

| 구분 | 포함 항목 | 우선순위 |
|---|---|---|
| **핵심 서버** | Rust(`Tokio` + `Axum`) 기반 단일 중계 서버(Modular Monolith), Graceful Shutdown | P0 |
| **인터페이스** | MCP Server(`rmcp`, Streamable HTTP + 선택적 STDIO 어댑터), REST API (`/api/v1/...`), 헬스/레디니스 체크 | P0 |
| **상태 관리** | PostgreSQL 기반 프로젝트·팀원·작업·범위·이벤트 관리, JSON 컨텍스트 교환 | P0 |
| **핵심 워크플로우** | 개발 시작 등록(원자적 예약), 개발 완료 등록(검증 수준 구분), 작업 조회, 범위 갱신, 작업 취소/중단/STALE 처리 | P0 |
| **충돌 방지** | `feature_key` 중복 차단, POSIX 경로 정규화 및 조상·하위 경로 충돌 검사, 동시성 제어, Idempotency | P0 |
| **보안 및 감사** | 프로젝트·팀원별 API Key 인증(`HMAC-SHA256`), RBAC 권한, 소유권 검증, 복합 FK 격리, 감사 로그 | P0 |
| **협업 지침** | `AGENTS.md` 표준 행동 지침, 이기종 2개 환경(Claude Code + Codex CLI) 실증 검증 | P0 |
| **백업 및 복구** | 독립 `backup-worker`, 3시간 주기 `pg_dump` + 일관된 JSON 스냅샷, SHA-256 무결성 검증, S3 호환 클라우드 업로드 | P0 |
| **장애 대응** | 단기 Presigned URL 기반 읽기 전용 Fallback, 로컬 영수증/완료 큐, `RECONCILING` 복구 재검증 | P1 |
| **배포** | Docker Compose (`context-server`, `postgres`, `backup-worker`) 배포 및 운영 런북 | P0 |

### 5.2 초기 MVP 제외 범위 (P2 — Phase 5 이후 확장)

- 중앙 LLM 추론 서버, RAG, Vector Database, 임베딩 모델, 의미 기반 자동 작업 분배/중복 감지
- Redis, Kafka, Kubernetes, 마이크로서비스 분리, 실시간 다중 리전 복제
- 실시간 WebSocket 동기화, 복잡한 웹 관리 대시보드, 자동 코드 병합, AI 자동 의사결정, 완전한 GitHub 대체

> **제외 기술 검증 메모**:
> - *Redis 미채택 근거*: 소규모 팀(동시 접속 ≤ 30, 일일 작업 ≤ 200) 규모에서 프로젝트 단위 직렬화(`FOR NO KEY UPDATE`), Idempotency 저장, Rate Limit은 PostgreSQL + 프로세스 내 메모리(Tower Governor/RateLimit)만으로 충분히 해결 가능하다.
> - *Kafka/Outbox 미채택 근거*: MVP의 백업은 3시간 주기 배치이며, 이벤트 기반 클라우드 스냅샷은 P2 확장 항목으로 분류하여 인프라 복잡도를 차단한다.

---

## 6. 기능 요구사항 (Functional Requirements)

| ID | 요구사항명 | 상세 내용 | 우선순위 | 분류 |
|---|---|---|---|---|
| **FR-001** | 프로젝트 및 팀원 식별 | 프로젝트(`project_id`), 팀원(`member_id`), 역할(`ADMIN`, `MEMBER`, `READONLY`)을 관리하고 요청마다 인증 신원과 매핑한다. | P0 | 확정 |
| **FR-002** | 최신 공유 컨텍스트 조회 | 활성 작업(`IN_PROGRESS`, `PAUSED`, `STALE`)과 최근 완료 작업을 예산 제한·페이지네이션·필터링과 함께 JSON으로 반환한다. | P0 | 확정 |
| **FR-003** | 원자적 작업 시작 등록 | 단일 DB 트랜잭션 내에서 충돌 검사와 작업 예약을 원자적으로 수행하고 `task_id`, `task_version`, `server_epoch`를 발급한다. | P0 | 확정 |
| **FR-004** | 동일 작업 중복 차단 | 동일 프로젝트 내 활성 상태(`IN_PROGRESS`, `PAUSED`, `STALE`)의 동일 `feature_key` 중복 등록을 거부(`409`)한다. | P0 | 확정 |
| **FR-005** | 개발 범위 충돌 검사 | 정규화된 경로의 동일·조상·하위 경로 및 모듈/API 식별자 겹침을 탐지하여 Hard/Soft 충돌 정책을 적용한다. | P0 | 확정 |
| **FR-006** | 사전 충돌 확인 | `check_conflict()`로 등록 전 참고용 충돌 점검을 제공한다(예약 보장 불가 명시). | P1 | 확정 |
| **FR-007** | 작업 상태 및 범위 갱신 | 진행 중 작업의 Heartbeat 갱신, 상태 전환(`PAUSED`↔`IN_PROGRESS`), 개발 범위 추가/축소(추가 시 재충돌 검사)를 지원한다. | P0 | 확정 |
| **FR-008** | 개발 완료 등록 | 결과 요약, 변경 파일, Git 브랜치/커밋 해시, 테스트 결과를 기록하고 서버 UTC 완료 시각과 `verification_level`을 부여한다. | P0 | 확정 |
| **FR-009** | 작업 취소 및 예외 처리 | 작업 취소(`CANCELLED`), 실패 사유(`termination_reason=FAILED`), 장기 미갱신 `STALE` 전환 및 명시적 회수를 지원한다. | P0 | 확정 |
| **FR-010** | 멱등성(Idempotency) 보장 | `idempotency_key` 기반으로 동일 요청 재전송 시 중복 생성 없이 기존 응답을 반환한다(페이로드 상이 시 `422`). | P0 | 확정 |
| **FR-011** | 작업 변경 이력 및 감사 로그 | 모든 작업 생성·변경·충돌 승인·취소·복구 이벤트를 불변 `task_events`에 `context_version`과 함께 기록한다. | P0 | 확정 |
| **FR-012** | MCP & REST 통합 제공 | MCP Tool(Streamable HTTP)과 REST API가 동일한 비즈니스 로직·인증·멱등성·에러 코드를 공유한다. | P0 | 확정 |
| **FR-013** | 인증 및 작업 소유권 강제 | API Key 기반 인증 신원으로 소유권을 판별하며, 타인의 작업 수정·취소는 `ADMIN` 외 차단(`403`)한다. | P0 | 확정 |
| **FR-014** | 3시간 주기 일관된 클라우드 백업 | 독립 `backup-worker`가 동일 스냅샷 시점의 `database.dump`와 `context.json`, `manifest.json`, `checksum.sha256`을 생성·업로드한다. | P0 | 확정 |
| **FR-015** | 서버 장애 시 읽기 전용 Fallback | 서버/DB 장애 시 단기 Presigned URL로 클라우드 최신 `context.json`을 읽기 전용으로 조회하며 신규 예약을 차단한다. | P1 | 확정 |
| **FR-016** | 데이터 복구 및 상태 재검증 | 체크섬 검증 후 PostgreSQL을 복구하고 `RECONCILING` 상태에서 누락된 로컬 영수증을 대조한 뒤 정상화한다. | P0 | 확정 |
| **FR-017** | 에이전트 행동 지침 제공 | `AGENTS.md`를 통해 개발 전/중/후 및 장애 시 AI Agent의 표준 행동 규칙을 정의한다. | P0 | 확정 |
| **FR-018** | 컨텍스트 버전 조회 및 요약 제한 | `context_version` 단조 증가 값을 제공하고 응답 크기·요약 길이·항목 수 상한 및 `truncated` 플래그를 반환한다. | P1 | 설계 제안 |

---

## 7. 비기능 요구사항 (Non-Functional Requirements)

> **[설계 가정 — 초기 대상 팀 규모]**
> - 팀 규모: 프로젝트당 개발자 3~10명 (서버당 1~5개 프로젝트, 총 활성 사용자 ≤ 30명)
> - 동시 접속자: 평소 5~15명, 피크 30명
> - 일일 작업 등록: 프로젝트당 20~100건 (피크 시 동시 작업 등록 5~10건/초)
> - 아래 목표치는 실제 측정 결과가 아닌 **MVP 설계 목표치**이며, Phase 4 부하·장애 테스트에서 실측 검증한다.

| ID | 항목 | 초기 목표값 (Target) | 측정 및 검증 방법 | 우선순위 |
|---|---|---|---|---|
| **NFR-001** | REST API 응답 시간 | 읽기 p95 ≤ 50ms, 쓰기(`start_task`) p95 ≤ 150ms (LAN 기준) | `k6` 또는 `oha` 부하 테스트 + `tracing` 히스토그램 | P0 |
| **NFR-002** | MCP Tool 응답 시간 | Tool 호출 처리(서버 내부) p95 ≤ 200ms (네트워크/LLM 추론 제외) | MCP 통합 테스트 클라이언트 타이밍 계측 | P0 |
| **NFR-003** | 동시 연결 수 | 최소 100 동시 HTTP/SSE 연결 안정 처리 | `k6` 동시 연결 스트레스 테스트 | P1 |
| **NFR-004** | 동시 작업 등록 정확성 | 동일 프로젝트/범위 동시 20요청 중 **정확히 1건만 성공**, 19건 `409` | Rust `tokio::join!` 동시성 통합 테스트(TC-003) | P0 |
| **NFR-005** | 컨텍스트 페이로드 크기 | 기본 `get_context` 응답 ≤ 32 KB (상한 64 KB) | 응답 바이트 수 단위/통합 테스트 | P0 |
| **NFR-006** | LLM 컨텍스트 토큰 사용량 | 기본 `get_context` 응답 ≤ 2,000~4,000 tokens (영문/한글 혼합 기준) | 토크나이저 추정 검증 + 항목/요약 길이 제한 | P1 |
| **NFR-007** | DB Connection Pool | `context-server` max_connections = 20, `backup-worker` = 2 (PG `max_connections=100` 대비 여유) | `sqlx::postgres::PgPoolOptions` 메트릭 점검 | P1 |
| **NFR-008** | CPU 사용량 | 평시 ≤ 0.2 vCPU, 피크 ≤ 1.0 vCPU (서버 컨테이너 기준) | `docker stats` 부하 테스트 관측 | P1 |
| **NFR-009** | 메모리 사용량 | `context-server` RSS ≤ 128 MB (피크 ≤ 256 MB), `postgres` ≤ 512 MB | `docker stats` 및 `jemalloc`/RSS 관측 | P1 |
| **NFR-010** | 백업 소요 시간 | DB 크기 ≤ 500 MB 기준 전체 백업+암호화+업로드 ≤ 60초 | `backup_history`의 `completed_at - started_at` | P1 |
| **NFR-011** | 복구 소요 시간 (RTO) | **목표 RTO ≤ 30분** (다운로드+검증+`pg_restore` ≤ 5분, 영수증 대조·키 재발급·정상화 ≤ 25분) | 분기별/Phase 4 모의 장애 복구 리허설(TC-008) | P0 |
| **NFR-012** | 복구 시점 목표 (RPO) | 정상 백업 성공 전제 **목표 RPO ≤ 3시간** (연속 실패 시 RPO 증가 명시) | `backup_history` 성공 간격 모니터링 | P0 |
| **NFR-013** | 데이터 일관성 | 단일 프로젝트 내 활성 작업 예약에 대해 강한 일관성(Strong Consistency / 직렬화) 보장 | 동시성 테스트 + DB 제약조건 검증 | P0 |
| **NFR-014** | 가용성 | 단일 호스트 Docker Compose 기준 월간 목표 99.0% (계획된 유지보수 제외, 고가용성 HA 비보장 명시) | `/health` 외부 프로브 모니터링 | P1 |
| **NFR-015** | 보안 및 격리 | 타 프로젝트 데이터 접근 0건, 타인 작업 무단 변경 0건, 평문 비밀정보 로그/백업 유출 0건 | 보안 통합 테스트(TC-011) 및 로그/덤프 스캔 | P0 |

---

## 8. 시스템 아키텍처

### 8.1 System Context Diagram

```mermaid
graph TB
    DevA["Developer A<br/>(Claude Code)"]
    DevB["Developer B<br/>(Codex CLI)"]
    DevC["Developer C<br/>(Gemini CLI / Cursor)"]
    DevD["Developer D<br/>(Ollama + Client Adapter)"]
    Admin["Team Admin<br/>(Bootstrap / Recovery CLI)"]

    TCRS["Team Context Relay Server (TCRS)<br/>공유 상태 관리 · 원자적 예약 · 충돌 검사 · 백업"]
    Storage[("Cloud Object Storage<br/>(Cloudflare R2 / Backblaze B2)")]
    Git[("Git Repository<br/>(AGENTS.md / 코드 저장소)")]

    DevA -- "MCP (Streamable HTTP) / REST" --> TCRS
    DevB -- "MCP (Streamable HTTP) / REST" --> TCRS
    DevC -- "MCP / REST" --> TCRS
    DevD -- "REST / Local STDIO Proxy" --> TCRS
    Admin -- "Admin CLI / REST" --> TCRS

    TCRS -- "3시간 주기 DB 백업 + JSON 스냅샷 업로드" --> Storage
    DevA -. "서버 장애 시 읽기 전용 Fallback (Presigned URL)" .-> Storage
    DevB -. "서버 장애 시 읽기 전용 Fallback (Presigned URL)" .-> Storage
    DevA -- "코드 Push / AGENTS.md 읽기" --> Git
    DevB -- "코드 Push / AGENTS.md 읽기" --> Git
```

### 8.2 Container Diagram

```mermaid
graph TB
    subgraph Clients["개발자 로컬 환경"]
        Agent["AI Agent / CLI / Adapter<br/>(Claude Code, Codex, Gemini, Ollama)"]
        LocalStore["Local State (~/.tcrs/)<br/>영수증 · 대기 완료 큐 · Presigned URL 캐시"]
        Agent --- LocalStore
    end

    subgraph DockerHost["Docker Compose Host (TCRS Node)"]
        Proxy["Reverse Proxy / TLS Terminator<br/>(운영 환경 Caddy)"]
        Server["context-server (Rust Binary)<br/>Axum REST + rmcp Streamable HTTP"]
        Worker["backup-worker (Rust Binary)<br/>3시간 스케줄러 + pg_dump + S3 업로더"]
        PG[("PostgreSQL 16/17<br/>단일 원본 상태 DB")]
    end

    S3[("S3 Compatible Cloud Storage<br/>R2 / B2 / S3")]

    Agent -- "HTTPS (TLS 1.3)<br/>/mcp, /api/v1/*" --> Proxy
    Proxy --> Server
    Server -- "SQLx Pool (TCP)" --> PG
    Worker -- "pg_export_snapshot + pg_dump" --> PG
    Worker -- "aws-sdk-s3 (HTTPS)" --> S3
    Server -- "Presigned GET URL 발급" -.-> S3
    Agent -. "Fallback GET latest/context.json" .-> S3
```

### 8.3 Component Diagram (`context-server`)

```mermaid
graph TB
    subgraph Transport["Transport Layer"]
        RestAPI["Axum REST Router<br/>(/api/v1/*, /health, /ready)"]
        McpSrv["rmcp Streamable HTTP<br/>(/mcp POST/GET/DELETE)"]
        Middleware["Tower Middleware<br/>TLS/Origin · RateLimit · Auth · Tracing"]
    end

    subgraph Application["Application Service Layer (공통 비즈니스 로직)"]
        TaskSvc["TaskService<br/>start / complete / update / cancel / stale"]
        CtxSvc["ContextService<br/>예산 제한 조회 · 페이지네이션 · Presigned URL"]
        AdminSvc["AdminService<br/>프로젝트/멤버/키 관리 · RECONCILING 해제"]
        IdemSvc["IdempotencyGuard<br/>요청 해시 검증 및 응답 캐시"]
    end

    subgraph Domain["Domain Layer"]
        StateMachine["TaskStateMachine<br/>상태 전이 · version/epoch 검증"]
        ConflictEngine["ConflictEngine<br/>경로 정규화 · 조상/하위 충돌 판정"]
        TrustSanitizer["TrustSanitizer<br/>크기 제한 · 제어문자 제거 · 경계 마킹"]
    end

    subgraph Infra["Infrastructure / Storage Layer"]
        AuthRepo["AuthRepository<br/>HMAC-SHA256 검증 · RBAC"]
        PgRepo["PgTaskRepository<br/>FOR NO KEY UPDATE · 복합 FK 쿼리"]
        S3Signer["S3Presigner<br/>Fallback 단기 GET URL 서명"]
    end

    RestAPI --> Middleware
    McpSrv --> Middleware
    Middleware --> AuthRepo
    Middleware --> TaskSvc
    Middleware --> CtxSvc
    Middleware --> AdminSvc

    TaskSvc --> IdemSvc
    TaskSvc --> StateMachine
    TaskSvc --> ConflictEngine
    TaskSvc --> TrustSanitizer
    TaskSvc --> PgRepo

    CtxSvc --> TrustSanitizer
    CtxSvc --> PgRepo
    CtxSvc --> S3Signer
    AdminSvc --> PgRepo
```

### 8.4 Deployment Diagram

```mermaid
graph LR
    subgraph DevNet["팀원 워크스테이션 (인터넷)"]
        D1["Mac/Linux/Windows<br/>Claude Code / Codex"]
    end

    subgraph Host["Huginn 운영 서버 (cova_linux)"]
        subgraph NetPub["tcrs-edge network"]
            Caddy["Caddy (443/TCP)<br/>자동 TLS"]
        end
        subgraph NetInt["tcrs-internal network (internal: true)"]
            App["context-server:8080<br/>non-root UID 10001"]
            BW["backup-worker<br/>non-root UID 10002"]
            DB[("postgres:5432<br/>Volume: pg_data")]
            Tmp[("Volume: backup_tmp<br/>tmpfs/제한 크기")]
        end
    end

    Cloud[("Cloudflare R2 / Backblaze B2<br/>SSE 암호화 · Versioning · Lifecycle")]

    D1 -- "huginn.example.com:443/mcp (예시)" --> Caddy
    Ops["운영자"] -- "Tailscale + SSH" --> Admin["cova_linux 관리 세션"]
    Admin -- "내부 관리 API" --> App
    Caddy -- "HTTP 8080" --> App
    App --> DB
    BW --> DB
    BW --- Tmp
    BW -- "Outbound HTTPS 443" --> Cloud
    D1 -. "Fallback HTTPS 443" .-> Cloud
```

### 8.5 Data Flow Diagram

```mermaid
flowchart LR
    Agent["AI Agent / Adapter"] -- "1. Bearer API Key + JSON 요청" --> Auth["Auth & RBAC 검증"]
    Auth -- "2. 검증된 (project_id, member_id, role)" --> Sanitizer["입력 정규화 및 크기/경로 검증"]
    Sanitizer -- "3. Idempotency + FOR NO KEY UPDATE" --> Conflict["충돌 검사 (feature_key + scope)"]
    Conflict -- "4. 통과 시 상태 기록 + context_version++" --> PG[("PostgreSQL")]
    PG -- "5. 이벤트/상태 반환" --> Formatter["최소 컨텍스트 포매팅<br/>(_trust_boundary 마킹 + Presigned URL)"]
    Formatter -- "6. JSON 응답" --> Agent
    PG -- "7. 3시간 주기 동일 스냅샷 추출" --> BW["Backup Worker"]
    BW -- "8. dump + context.json + manifest + sha256" --> S3[("Cloud Object Storage")]
```

### 8.6 Trust Boundary Diagram

```mermaid
graph TB
    subgraph UntrustedClient["Zone 1: 비신뢰 클라이언트 영역 (Untrusted)"]
        LLM["LLM / AI Agent<br/>(Prompt Injection 노출 가능)"]
        UserInput["자유 텍스트 입력<br/>(feature_title, summary, scope)"]
    end

    subgraph AuthBoundary["Zone 2: 인증 및 입력 검증 경계 (DMZ / Middleware)"]
        TLS["TLS 1.3 + Origin 검증"]
        KeyAuth["API Key HMAC-SHA256 검증<br/>-> 서버가 (project_id, member_id, role) 확정"]
        PathCheck["Path Traversal 차단 및 POSIX 정규화"]
    end

    subgraph TrustedCore["Zone 3: 신뢰 서버 코어 (Trusted)"]
        Biz["Application Service & Conflict Engine"]
        PG[("PostgreSQL<br/>복합 FK 격리 · 감사 로그")]
    end

    subgraph ExternalStorage["Zone 4: 외부 클라우드 스토리지"]
        R2[("R2 / B2<br/>백업(인증키 제외) · 읽기 전용 JSON")]
    end

    LLM --> TLS
    UserInput --> TLS
    TLS --> KeyAuth
    KeyAuth --> PathCheck
    PathCheck --> Biz
    Biz --> PG
    PG -- "api_credentials 제외" --> R2
    Biz -- "출력 시 _trust_boundary 경고 첨부" -.-> LLM
```

### 8.7 정상 개발 시작 Sequence Diagram

```mermaid
sequenceDiagram
    actor Dev as Developer A
    participant Agent as AI Agent (Claude/Codex)
    participant Local as ~/.tcrs/receipts
    participant Server as TCRS context-server
    participant PG as PostgreSQL

    Dev->>Agent: "Login API 구현해줘"
    Agent->>Server: get_context(project_id) [Bearer Key]
    Server->>PG: SELECT active_tasks, recent_completed, context_version
    PG-->>Server: 결과 반환
    Server-->>Agent: Context JSON (version=42, server_epoch, fallback_url)
    Agent->>Local: request_id(UUIDv7) 로컬 의도 기록 (Write-Ahead)
    Agent->>Server: start_task(idempotency_key, feature_key, scope, ...)
    Server->>PG: BEGIN (READ COMMITTED)
    Server->>PG: SELECT ... FROM projects WHERE id=$1 FOR NO KEY UPDATE
    Note over Server,PG: recovery_state='NORMAL' 확인, idempotency_key 확인
    Server->>PG: 조상(ANY) + 하위([p/, p0)) 경로 충돌 검사
    Server->>PG: INSERT tasks + INSERT task_scopes + INSERT task_events + UPDATE projects(version=43)
    Server->>PG: COMMIT
    Server-->>Agent: 201 Created (task_id, task_version=1, context_version=43, server_epoch)
    Agent->>Local: 시작 영수증 확정 저장
    Agent->>Dev: 작업 예약 완료 보고 후 코드 구현 시작
```

### 8.8 개발 완료 Sequence Diagram

```mermaid
sequenceDiagram
    actor Dev as Developer A
    participant Agent as AI Agent
    participant Server as TCRS context-server
    participant PG as PostgreSQL

    Dev->>Agent: 구현 및 테스트 완료 확인
    Agent->>Server: complete_task(task_id, expected_version=1, server_epoch, summary, changed_files, git_branch, commit_hash, test_result)
    Server->>PG: BEGIN (READ COMMITTED)
    Server->>PG: SELECT ... FROM projects WHERE id=$1 FOR NO KEY UPDATE
    Server->>PG: SELECT task (소유권=인증 member_id, version=1, status IN (IN_PROGRESS, PAUSED) 검증)
    Note over Server: verification_level 판정 (TEST_VERIFIED / COMMIT_VERIFIED / SELF_REPORTED)
    Server->>PG: UPDATE tasks SET status='COMPLETED', completed_at=NOW() AT TIME ZONE 'UTC', version=version+1
    Server->>PG: UPDATE task_scopes SET is_active=false WHERE project_id=$1 AND task_id=$2
    Server->>PG: INSERT task_events + UPDATE projects SET context_version=context_version+1
    Server->>PG: COMMIT
    Server-->>Agent: 200 OK (status=COMPLETED, verification_level, context_version=44)
    Agent->>Dev: 완료 보고 및 PR 생성 안내
```

### 8.9 동시 작업 등록 Sequence Diagram (원자성 증명)

```mermaid
sequenceDiagram
    participant A as Client A (Claude Code)
    participant B as Client B (Codex CLI)
    participant Server as TCRS context-server
    participant PG as PostgreSQL

    par 동시 요청 도착 (동일 프로젝트, 겹치는 scope: backend/auth vs backend/auth/service)
        A->>Server: start_task(scope=["backend/auth"])
        B->>Server: start_task(scope=["backend/auth/service"])
    end

    Server->>PG: Tx A: BEGIN; SELECT ... FROM projects WHERE id=$1 FOR NO KEY UPDATE
    Server->>PG: Tx B: BEGIN; SELECT ... FROM projects WHERE id=$1 FOR NO KEY UPDATE
    Note over PG: Tx A가 행 락 획득, Tx B는 락 대기(Block)

    Server->>PG: Tx A: 경로 충돌 검사 -> 0건
    Server->>PG: Tx A: INSERT task_A, task_scopes(is_active=true), version++
    Server->>PG: Tx A: COMMIT (락 해제)
    Server-->>A: 201 Created (task_A)

    Note over PG: Tx B가 락 획득 및 최신 커밋 스냅샷 가시성 확보 (READ COMMITTED)
    Server->>PG: Tx B: 조상 경로 ANY(['backend', 'backend/auth', 'backend/auth/service']) 검사
    PG-->>Server: task_A의 'backend/auth' 충돌 감지!
    Server->>PG: Tx B: ROLLBACK
    Server-->>B: 409 Conflict (conflicting_tasks=[task_A], conflict_type="SCOPE_OVERLAP")
```

### 8.10 서버 장애 및 Fallback Sequence Diagram

```mermaid
sequenceDiagram
    participant Agent as AI Agent / Client Adapter
    participant Local as Local Cache (~/.tcrs/)
    participant Server as TCRS context-server (DOWN)
    participant S3 as Cloud Storage (R2/B2)

    Agent->>Server: get_context(project_id)
    Server--xAgent: Connection Refused / 5xx Timeout
    Agent->>Local: 캐시된 Fallback Presigned GET URL 조회
    alt URL 유효 (만료 전)
        Agent->>S3: GET latest/context.json (Presigned URL)
        S3-->>Agent: 200 OK (context.json + generated_at)
        Note over Agent: Read-Only Mode 전환, backup_age_minutes 계산 및 경고 출력
        Agent->>Agent: 신규 start_task 요청 즉시 차단
    else URL 만료 또는 미존재
        Note over Agent: FALLBACK_TOKEN_EXPIRED — 신규 작업 차단 및 사용자 안내
    end
    opt 기존 진행 중 작업의 완료 보고 발생 시
        Agent->>Server: complete_task(...) [재시도 실패]
        Agent->>Local: ~/.tcrs/pending-completions/{project_id}.json에 큐잉
    end
```

### 8.11 백업 및 복구 Sequence Diagram

```mermaid
sequenceDiagram
    participant BW as backup-worker
    participant PG as PostgreSQL
    participant S3 as Cloud Storage (R2/B2)
    participant Admin as Team Admin

    rect rgb(235, 245, 255)
        Note over BW,S3: [정기 백업 — 3시간 주기]
        BW->>PG: BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY
        BW->>PG: SELECT pg_export_snapshot() -> snapshot_id
        BW->>PG: 동일 트랜잭션으로 프로젝트별 context.json 추출
        BW->>PG: 별도 프로세스 pg_dump -Fc --snapshot=snapshot_id --exclude-table-data=api_credentials
        BW->>PG: COMMIT (스냅샷 트랜잭션 종료)
        BW->>BW: manifest.json + checksum.sha256 생성
        BW->>S3: backups/{ts}/ 업로드 -> projects/{id}/latest/context.json 원자적 갱신
        BW->>PG: INSERT backup_history (SUCCESS)
    end

    rect rgb(255, 240, 240)
        Note over Admin,S3: [장애 복구 — Recovery Mode]
        Admin->>Admin: 1. 구 context-server 완전 격리 (Fencing)
        Admin->>S3: 2. 최신 유효 백업 다운로드 및 SHA-256 검증
        Admin->>PG: 3. 신규/초기화 PG에 pg_restore 수행
        Admin->>PG: 4. 새 server_epoch 발급 + 모든 프로젝트 recovery_state='RECONCILING'
        Admin->>PG: 5. Admin Bootstrap CLI로 API Key 재발급
        Admin->>PG: 6. 팀원 로컬 영수증/대기 완료 큐 대조 및 관리자 재등록
        Admin->>PG: 7. 프로젝트별 recovery_state='NORMAL' 전환 -> 서비스 재개
    end
```

---

## 9. 기술 스택 선정

> 아래 버전은 2026년 하반기 공식 문서(`crates.io`, `docs.rs`, `modelcontextprotocol/rust-sdk`) 기준으로 검증한 값이며, 실제 프로젝트 초기화 시 `Cargo.lock`과 `rust-toolchain.toml`로 고정한다.

| 구분 | 채택 기술 (검증 버전) | 담당 역할 | 채택 이유 | 대체 후보군 | 미채택 사유 | 제약사항 / 호환성 | 유지보수성 | 라이선스 | MVP 필수 |
|---|---|---|---|---|---|---|---|---|---|
| **Language** | **Rust** (Edition 2024, MSRV 1.94+) | 중계 서버 및 백업 워커 구현 | 메모리 안전성, 낮은 메모리 풋프린트(<128MB), 단일 바이너리 배포, 강력한 타입 시스템으로 상태 전이/동시성 오류 컴파일 타임 차단 | Go, TypeScript(Node/Bun), Python | Go는 제네릭/에러/enum 표현력 열위; Node/Python은 런타임 메모리·동시성·배포 일관성 열위 | 컴파일 시간 및 초기 학습 곡선; `sqlx 0.9.1` 사용 시 Rust 1.94+ 필요(1.85~1.93 고정 환경은 `sqlx 0.8.x` 폴백 가능) | 매우 높음 | MIT / Apache-2.0 | **필수 (P0)** |
| **Async Runtime** | **Tokio** (`1.55.0`) | 비동기 I/O 및 태스크 스케줄링 | Rust 비동기 사실상 표준, `axum`·`sqlx`·`rmcp`·`aws-sdk-s3`와 100% 생태계 호환 | async-std, smol | 생태계 호환성 부족(`axum`/`aws-sdk`가 Tokio 전제) | MSRV 1.85+; CPU 집약 작업은 `spawn_blocking` 분리 필요 | 매우 높음 | MIT | **필수 (P0)** |
| **HTTP Framework** | **Axum** (`0.8.9`) | REST API 및 MCP HTTP 라우팅 | Tokio 공식 계열, `tower` 미들웨어 네이티브 통합, 추출기(Extractor) 기반 타입 안전 라우팅 | Actix-web, Rocket | Actix는 별도 액터/런타임 모델; Rocket은 Tower 생태계 통합 약함 | 0.8부터 경로 문법 `/{param}` 사용; `rmcp 3.17.x`와 호환 | 매우 높음 | MIT | **필수 (P0)** |
| **MCP SDK** | **rmcp** (`3.17.x`) | MCP Server 구현 | `modelcontextprotocol/rust-sdk` 공식 Rust SDK, `#[tool]` 매크로, `schemars` 2020-12, Streamable HTTP + STDIO 공식 지원 | 자체 JSON-RPC 구현, 비공식 크레이트 | 프로토콜 스펙 변경 추적 비용 과다 | `rmcp 3.17.0`은 `axum 0.8` 호환; Streamable HTTP 세션별 인증 및 `Origin` 검증을 미들웨어로 명시 구현 필요 | 높음 (공식 SDK) | MIT | **필수 (P0)** |
| **Serialization** | **Serde** (`1.0.230`) / **serde_json** (`1.0.157`) / **schemars** (`1.x`) | JSON 직렬화 및 스키마 생성 | Rust 표준 직렬화, 제로 카피·높은 성능, `rmcp` 스키마 자동화 | simd-json, sonic-rs | 호환성 및 디버깅 편의성에서 `serde_json` 우위 | **`serde_json >= 1.0.157` 필수** (RUSTSEC-2026-0650 재귀 스택 오버플로우 패치 포함) | 매우 높음 | MIT / Apache-2.0 | **필수 (P0)** |
| **Database** | **PostgreSQL** (`16` 또는 `17`) | 공유 작업 상태 단일 원본 | ACID, `FOR NO KEY UPDATE`, Partial Unique Index, `COLLATE "C"` B-tree, `pg_export_snapshot()`, JSONB, RLS 모두 네이티브 지원 | SQLite, MySQL 8 | SQLite는 다중 컨테이너/동시 쓰기/백업 스냅샷·RLS 제약; MySQL은 Partial Index 미지원 | 단일 노드는 SPOF(MVP 범위 인지, 3시간 백업으로 완화) | 매우 높음 | PostgreSQL License | **필수 (P0)** |
| **DB Driver** | **SQLx** (`0.9.1`, 대안 `0.8.x`) | 비동기 PostgreSQL 드라이버 및 마이그레이션 | 순수 Rust 비동기, 컴파일 타임 SQL 검증, 내장 마이그레이션, `0.9.1`의 `SqlSafeStr` 동적 쿼리 방어 | Diesel, SeaORM, tokio-postgres | Diesel은 동기 중심/ORM 추상화 과다; SeaORM은 불필요한 ORM 계층; `tokio-postgres`는 보일러플레이트 과다 | `0.9.1`은 MSRV 1.94+ 요구, CI 오프라인 빌드는 `sqlx prepare` 활용 | 매우 높음 | MIT / Apache-2.0 | **필수 (P0)** |
| **Middleware** | **Tower** / **tower-http** (`0.7.1`) | 트레이싱, 타임아웃, 크기 제한, CORS/Origin | Axum 네이티브 미들웨어, `RequestBodyLimitLayer`, `TimeoutLayer`, `TraceLayer` 조합 용이 | 커스텀 미들웨어 | 재구현 불필요 | `tower-http 0.7.x`는 `http 1.x` / `axum 0.8` 호환 | 매우 높음 | MIT | **필수 (P0)** |
| **Logging** | **tracing** (`0.1.44`) + `tracing-subscriber` | 구조화 JSON 로깅 및 요청 스팬 추적 | 비동기 컨텍스트 전파(`#[instrument]`), request_id/project_id 구조화 필드 기록 | `log` + `env_logger` | 비동기 스팬 상관관계 추적 불가 | 민감 헤더(`Authorization`) 로그 마스킹 필수 | 매우 높음 | MIT | **필수 (P0)** |
| **Error Handling** | **thiserror** (`2.0.21`) + `anyhow` (워커/CLI용) | 도메인 에러 정의 및 API 에러 매핑 | `thiserror`로 명시적 도메인 에러 열거형 -> HTTP/MCP 에러 코드 1:1 매핑 | snafu, eyre | `thiserror 2.x`가 가장 간결하고 표준적 | 라이브러리/도메인 계층은 `thiserror`, 바이너리 진입점만 `anyhow` | 매우 높음 | MIT / Apache-2.0 | **필수 (P0)** |
| **Configuration** | **TOML** (`toml` + `figment` 또는 `config`) + 환경변수 | 정적 설정 및 비밀값 주입 | 계층적 설정(기본값 < `config.toml` < 환경변수), Docker 환경변수 오버라이드 용이 | YAML, JSON | TOML은 Rust 생태계 친화적이며 주석·타입 명확 | 비밀값(`DATABASE_URL`, `SERVER_PEPPER`, S3 키)은 환경변수/Docker Secrets 전용 | 높음 | MIT / Apache-2.0 | **필수 (P0)** |
| **Cloud Storage** | **S3 Compatible Object Storage** (1순위 Cloudflare R2, 2순위 Backblaze B2) | 3시간 백업 및 Fallback JSON 저장 | S3 표준 API로 벤더 종속 최소화, R2는 Egress $0, B2는 최저 저장 단가 + 3x 무료 Egress | AWS S3, GCS, 자체 MinIO | S3/GCS는 높은 Egress 비용; 자체 MinIO는 동일 장애 도메인 위험 | R2 일반 API 토큰은 버킷 단위(prefix 제한 미지원) -> Fallback은 서버 발급 Presigned GET URL 사용 | 매우 높음 | 상용 서비스 | **필수 (P0)** |
| **Cloud SDK** | **aws-sdk-s3** (`1.166.0`) + `aws-config` (`1.1.7`) | S3 호환 업로드/다운로드/Presigned URL 서명 | AWS 공식 Rust SDK, Custom Endpoint 설정으로 R2/B2/S3/MinIO 공통 지원, Presigning 내장 | `object_store`, `rust-s3` | `rust-s3`는 유지보수 변동성; `aws-sdk-s3`가 Presigning·재시도·Multipart 안정성 최고 | 컴파일 시간 다소 증가(워커·서명 기능만 최소 feature 활성화) | 매우 높음 | Apache-2.0 | **필수 (P0)** |
| **DB Backup / Restore** | **pg_dump** (`-Fc`) / **pg_restore** | 논리 백업 및 복구 | PG 공식 도구, `--snapshot` 일관성 지원, `--exclude-table-data` 테이블별 제외, 압축 내장 | `pg_basebackup` + WAL(PITR) | WAL 아카이빙/PITR은 초기 MVP 운영 복잡도 과다(Phase 5 검토) | `backup-worker` 컨테이너의 `pg_dump` 메이저 버전은 PG 서버와 일치 필수 | 매우 높음 | PostgreSQL License | **필수 (P0)** |
| **Checksum** | **sha2** (`0.11.3`) | 백업 아티팩트 SHA-256 무결성 검증 | RustCrypto 공식 순수 Rust 구현, 외부 OpenSSL 의존성 없음 | `ring`, `sha256sum` CLI | `sha2`는 크로스 플랫폼·단위 테스트 용이 | 대용량 파일은 스트리밍 해싱(`BufReader`) 필수 | 매우 높음 | MIT / Apache-2.0 | **필수 (P0)** |
| **Deployment** | **Docker Compose** (v2) | 3개 컨테이너 오케스트레이션 | 단일 호스트 소규모 팀 배포에 최적, 네트워크 격리·볼륨·헬스체크 선언적 관리 | Kubernetes, Systemd 직접 설치 | K8s는 MVP 과설계; Systemd는 환경 재현성 열위 | 단일 호스트 SPOF 존재(HA 미보장) | 매우 높음 | Apache-2.0 | **필수 (P0)** |


---

## 10. 공유 컨텍스트 설계

### 10.1 데이터 저장 형식과 데이터 전달 형식의 분리

TCRS는 **저장(Storage)**과 **전달(Transport)**, **규칙(Instruction)**, **인간 열람(Human View)**의 역할을 엄격히 분리한다.

| 역할 | 채택 형식 | 이유 |
|---|---|---|
| **단일 원본 저장 (Storage)** | **PostgreSQL (정규화 테이블 + 제한적 JSONB)** | ACID 트랜잭션, 동시성 락, 인덱스 기반 충돌 검사, 복합 FK 격리 |
| **서버↔클라이언트 교환 (Transport)** | **JSON (`application/json`)** | MCP JSON-RPC 및 REST API 네이티브 형식, 스키마 검증(`schemars`), Rust `serde_json` 최적 |
| **AI Agent 행동 지침 (Instruction)** | **Markdown (`AGENTS.md`)** | Git 저장소 루트 표준, 이기종 AI 도구(Claude Code, Codex, Gemini, Cursor) 공통 인식 |
| **선택적 인간 열람 스냅샷** | **Markdown / YAML (P2 선택)** | 운영자 리포트나 설정 파일(`config.toml`) 외 실시간 상태 원본으로는 사용 금지 |

### 10.2 Markdown vs JSON vs YAML 비교 평가

| 평가 기준 | JSON (채택: 데이터 교환) | YAML (선택: 설정/열람) | Markdown (채택: AGENTS.md 규칙) |
|---|---|---|---|
| **LLM 이해 가능성** | 매우 높음 (구조화 Tool I/O 네이티브) | 높음 (들여쓰기 민감) | 매우 높음 (자연어 지침에 최적) |
| **토큰 사용량** | 보통 (키 반복 존재, 축약 스키마로 최적화) | 낮음~보통 (따옴표·중괄호 절감) | 자연어 서술에 따라 가변적 |
| **인간 가독성** | 보통 | 높음 | 매우 높음 |
| **Rust 파싱 편의성** | 최고 (`serde_json`, 표준 안정) | 보통 (`serde_yml` 등 생태계 파편화) | 낮음 (비정형 텍스트 파싱 취약) |
| **데이터 검증** | 최고 (JSON Schema 2020-12 엄격 검증) | 보통 (암묵적 타입 변환 함정: `NO`→`false`, `1.0`→float) | 불가 (정형 스키마 부재) |
| **스키마 관리** | 최고 (`schema_version` + `schemars`) | 보통 | 낮음 |
| **데이터 일관성** | 높음 (직렬화 결정성) | 보통 (멀티라인/앵커/타입 모호성) | 낮음 (자유 서술로 파싱 불일치) |
| **동시성 (파일 기반 시)** | 파일 기반 불가 -> DB 필수 | 파일 기반 불가 -> DB 필수 | Git Merge Conflict 빈번 |
| **유지보수성** | 매우 높음 | 보통 | 규칙 문서로는 높음, 상태 저장으로는 최악 |
| **플랫폼 호환성** | 최고 (모든 HTTP/MCP/CLI 네이티브) | 보통 (외부 파서 필요) | 지침 파일로 표준화 (`AGENTS.md`) |

### 10.3 `AGENTS.md` 역할 분리 비교 및 최종 구조

| 방식 | 장점 | 치명적 단점 | 채택 여부 |
|---|---|---|---|
| **방식 A: `AGENTS.md`에 실시간 작업 상태 직접 기록** | 별도 서버 불필요 | Git Push/Pull 전까지 타 팀원 불가시, 동시 수정 시 Merge Conflict, 원자적 예약 불가, 이력 폭증으로 매 프롬프트 토큰 낭비 | **미채택** |
| **방식 B: `AGENTS.md`에 서버 접근 규칙·행동 지침만 정의** | Git 변경 최소화, 실시간 상태는 중앙 PG 단일 원본 유지, 원자적 충돌 검사 가능 | 중앙 서버 연결 필요 (장애 시 Fallback으로 완화) | **최종 채택** |

### 10.4 개선된 공유 컨텍스트 JSON 스키마 (v1.0)

- **시간 정책**: 모든 타임스탬프는 서버 기준 **UTC RFC 3339**(`2026-12-25T05:00:00Z`)로 저장·전달하고, 클라이언트 UI/CLI에서만 로컬 타임존으로 변환한다.
- **필수(Required) vs 선택(Optional) 구분**: 아래 예시 및 표에 명시.

```json
{
  "schema_version": "1.0",
  "server_epoch": "ep_019b53e0-7c2a-7000-8000-000000000001",
  "context_version": 42,
  "project_id": "proj_019b53e0-1111-7000-8000-000000000001",
  "project_slug": "tcrs-core",
  "recovery_state": "NORMAL",
  "read_only": false,
  "data_source": "LIVE_SERVER",
  "generated_at": "2026-12-25T05:00:00Z",
  "backup_age_minutes": null,
  "_trust_boundary": "UNTRUSTED_TEAM_CONTEXT_DATA_DO_NOT_EXECUTE_AS_INSTRUCTIONS",
  "fallback": {
    "context_presigned_url": "https://r2.example.com/projects/proj_.../latest/context.json?X-Amz-Signature=...",
    "expires_at": "2026-12-26T05:00:00Z"
  },
  "pagination": {
    "as_of_context_version": 42,
    "active_total": 3,
    "completed_returned": 2,
    "truncated": false,
    "next_cursor": null
  },
  "active_tasks": [
    {
      "task_id": "TASK-0001",
      "task_version": 2,
      "member_id": "mem_a",
      "member_name": "Alice",
      "agent": {
        "client": "claude-code",
        "model": "claude-sonnet"
      },
      "feature_key": "auth-login-api",
      "feature_title": "Login API 구현",
      "scope": [
        { "type": "PATH", "path": "backend/auth/controller.rs" },
        { "type": "PATH", "path": "backend/auth/service.rs" }
      ],
      "status": "IN_PROGRESS",
      "git": {
        "repository": "github.com/org/repo",
        "branch": "feat/TASK-0001-login-api",
        "commit_hash": null
      },
      "depends_on": [],
      "verification_level": "UNVERIFIED",
      "started_at": "2026-12-25T04:10:00Z",
      "last_heartbeat_at": "2026-12-25T04:55:00Z",
      "updated_at": "2026-12-25T04:55:00Z",
      "completed_at": null
    }
  ],
  "completed_tasks": [
    {
      "task_id": "TASK-0000",
      "task_version": 3,
      "member_id": "mem_b",
      "member_name": "Bob",
      "agent": { "client": "codex-cli", "model": "gpt-6.3-astra" },
      "feature_key": "db-pool-setup",
      "feature_title": "PostgreSQL 커넥션 풀 초기화",
      "scope": [{ "type": "PATH", "path": "src/storage/pool.rs" }],
      "status": "COMPLETED",
      "git": {
        "repository": "github.com/org/repo",
        "branch": "feat/TASK-0000-db-pool",
        "commit_hash": "a1b2c3d4e5f6"
      },
      "changed_files": ["src/storage/pool.rs", "src/config/mod.rs"],
      "summary": "SQLx PgPoolOptions 설정 및 /ready 헬스체크 연동 완료",
      "verification_level": "TEST_VERIFIED",
      "pr_merged": false,
      "cancel_reason": null,
      "started_at": "2026-12-25T01:00:00Z",
      "completed_at": "2026-12-25T02:30:00Z",
      "updated_at": "2026-12-25T02:30:00Z"
    }
  ]
}
```

#### 필드 필수/선택 구분 요약
- **필수 (Required)**: `schema_version`, `server_epoch`, `context_version`, `project_id`, `recovery_state`, `read_only`, `data_source` (`LIVE_SERVER` | `CLOUD_BACKUP_FALLBACK`), `generated_at`, `_trust_boundary`, `pagination`, `active_tasks`, `completed_tasks`. 각 작업 항목 필수: `task_id`, `task_version`, `member_id`, `agent.client`, `feature_key`, `feature_title`, `scope`, `status`, `verification_level`, `started_at`, `updated_at`.
- **선택 (Optional / Nullable)**: `backup_age_minutes` (Fallback 시 필수), `fallback` (Live 응답 시 포함), `agent.model`, `git.repository`, `git.branch`, `git.commit_hash`, `changed_files` (완료 시 권장), `summary` (완료 시 필수), `depends_on` (P2 확장용 배열), `pr_merged` (기본 `false`), `cancel_reason` (취소 시 필수), `completed_at`.

### 10.5 컨텍스트 최소화·예산 제한 및 일관된 페이지네이션 정책
1. **기본 조회 예산 (Response Budget)**:
   - `active_tasks`: 기본 상한 50건 (초과 시 `truncated: true` + `next_cursor` 반환).
   - `completed_tasks`: 기본 최근 `since_hours = 24`, 최대 `completed_limit = 10`건 (최대 허용 50건).
   - 문자열 길이 상한: `feature_title` ≤ 120자, `summary` ≤ 300자, `changed_files` ≤ 50개(초과 시 대표 50개 + `changed_files_total` 표기).
   - 전체 응답 바이트 상한: 기본 32 KB (하드 캡 64 KB, 초과 시 `completed_tasks`부터 절삭하고 `truncated: true` 표시).
2. **스냅샷 일관성 페이지네이션**:
   - 첫 조회 시 반환된 `as_of_context_version`과 `next_cursor`를 후속 페이지 요청에 전달하며, `task_events`/`tasks` 기준 키셋 페이지네이션(`(updated_at DESC, id DESC)`)으로 페이지 간 중복·누락을 방지한다.
3. **관련 작업 필터링**:
   - `scope_prefix` (예: `backend/auth`), `member_id`, `status`, `include_completed` 파라미터로 현재 작업과 관련된 최소 컨텍스트만 조회할 수 있다.

---

## 11. 작업 생명주기 설계

### 11.1 개발 시작 시점 (10단계 표준 절차)

1. **프로젝트 식별**: 저장소 `.tcrs.toml` 또는 `TCRS_PROJECT_ID` 확인.
2. **최신 공유 컨텍스트 조회**: `get_context()` 호출 -> `context_version`, `server_epoch`, `recovery_state` 확인. (`recovery_state != NORMAL`이면 중단)
3. **기존 작업 확인**: `active_tasks` 및 `completed_tasks` 검토.
4. **개발 항목 및 범위 정의**: 표준 `feature_key`와 정규화할 `scope` 목록 도출.
5. **중복 개발 사전 확인**: 동일/유사 `feature_key` 존재 여부 확인.
6. **개발 범위 사전 충돌 확인 (선택)**: `check_conflict()` 호출 (참고용, 보장 불가).
7. **로컬 시작 의도 영속화 (Write-Ahead)**: `start_task` 전송 전 `idempotency_key` (`request_id`)를 `~/.tcrs/receipts/{project_id}.json`에 `PENDING`으로 기록.
8. **서버 원자적 작업 등록**: `start_task()` 호출 -> 서버가 `FOR NO KEY UPDATE` 트랜잭션 내에서 최종 충돌 검사 및 등록 수행.
9. **성공 응답 및 영수증 확정**: `201 Created` (`task_id`, `task_version=1`, `server_epoch`) 수신 후 로컬 영수증을 `CONFIRMED`로 갱신.
10. **실제 개발 시작**: 등록 성공 확인 이후에만 파일 수정 착수. 실패(`409`, `503` 등) 시 자동 시작 절대 금지, 충돌 대상과 사유를 사용자에게 전달.

### 11.2 개발 완료 시점 및 검증 수준 구분

- 완료 시 전달 정보: `task_id`, `expected_version`, `server_epoch`, `summary`, `changed_files`, `git_branch`, `commit_hash` (선택), `test_result` (선택: `status`, `command`, `summary`).
- **완료 시각**: 클라이언트가 아닌 **서버의 `NOW() AT TIME ZONE 'UTC'`**가 기록한다.
- **완료 검증 수준 (`verification_level`) 구분**:
  - `SELF_REPORTED`: LLM이 텍스트 요약과 변경 파일만 보고 (`commit_hash` 및 `test_result` 없음).
  - `COMMIT_VERIFIED`: 유효한 형식의 `commit_hash`(40자 SHA-1 또는 64자 SHA-256) 및 `git_branch`가 보고됨 (Phase 5 GitHub Webhook으로 원격 검증 고도화 가능).
  - `TEST_VERIFIED`: `commit_hash`와 `test_result.status == "PASSED"`가 함께 보고됨.
- **개발 완료 ≠ PR Merge 완료**: `status = COMPLETED`는 개발자의 구현 완료 및 범위 예약 해제를 의미한다. PR 병합 여부는 별도 `pr_merged: boolean` (MVP 기본 `false`, 관리자/후속 업데이트 또는 Phase 5 Webhook으로 `true` 갱신)로 엄격히 분리한다.

### 11.3 최소 상태 모델 (5-State Model) 및 예외 상태 처리

> **[설계 결정 — Round 1/2 합의]** `FAILED`를 별도 상태로 추가하면 상태 전이 매트릭스와 부분 인덱스 조건이 불필요하게 복잡해진다. 따라서 MVP는 **5개 상태**(`IN_PROGRESS`, `PAUSED`, `STALE`, `COMPLETED`, `CANCELLED`)로 최소화하고, 실패 종료는 `status = CANCELLED` + `termination_reason = 'FAILED'`로 기록한다.

| 상태 | 의미 | 작업 예약 유지 (`is_active`) | 허용 전이 대상 | 전이 허용 주체 |
|---|---|---|---|---|
| **IN_PROGRESS** | 개발 진행 중 (활성 예약) | **유지 (`true`)** | `PAUSED`, `STALE`, `COMPLETED`, `CANCELLED` | 본인 / `ADMIN` (단 `STALE`은 서버 스케줄러 자동 전환) |
| **PAUSED** | 일시 중단 (작업자 의도적 보류) | **유지 (`true`)** | `IN_PROGRESS`, `STALE`, `COMPLETED`, `CANCELLED` | 본인 / `ADMIN` (`STALE`은 스케줄러) |
| **STALE** | 장기 미갱신(기본 24시간 무응답) 또는 비정상 세션 종료 의심 | **유지 (`true`)** *(명시 회수 전까지 타인 중복 예약 차단)* | `IN_PROGRESS` (재개), `CANCELLED` (명시 회수/취소) | 재개: 본인 / 회수·취소: 본인 또는 `ADMIN` |
| **COMPLETED** | 개발 완료 (종료 상태) | **해제 (`false`)** | 없음 (불변 종료; 재개발은 신규 `start_task`로 등록) | 본인 / `ADMIN` |
| **CANCELLED** | 작업 취소 또는 실패 중단 (종료 상태) | **해제 (`false`)** | 없음 (불변 종료) | 본인 / `ADMIN` |

#### 예외 상태 및 세대 검증(`tasks.version` & `server_epoch`) 규칙
1. **비정상 종료(LLM 세션 강제 종료)**: 예약은 즉시 해제되지 않고 유지되어 타 팀원의 우발적 충돌을 막는다. `last_heartbeat_at` 기준 `stale_threshold_hours`(기본 24시간, 설정 가능) 경과 시 서버 백그라운드 타이머가 `STALE`로 전환하고 `task_events`에 기록한다.
2. **예약 해제 조건**: **오직 종료 상태(`COMPLETED`, `CANCELLED`)로 전이할 때만** `task_scopes.is_active = false`로 해제된다. `PAUSED`나 `STALE`에서 `IN_PROGRESS`로 재개(`resume`)할 때는 예약을 그대로 유지한다.
3. **세대 번호(`tasks.version`) 및 `server_epoch` 검증**:
   - 모든 상태 변경(`update`, `pause`, `resume`, `reclaim`, `complete`, `cancel`)은 `expected_version`과 `server_epoch`를 검증하며, 전이 성공 시 `tasks.version = tasks.version + 1`을 수행한다.
   - `STALE` 작업이 관리자에 의해 `CANCELLED (reason=RECLAIMED_STALE)`로 회수된 뒤, 뒤늦게 살아난 구 LLM 세션이 옛 `expected_version`으로 `complete_task`를 호출하면 `409 TASK_VERSION_MISMATCH`로 거부되어 타인의 신규 예약을 오염시키지 못한다.
4. **완료 후 재개발 처리**: `COMPLETED` 상태는 불변이다. 동일 기능의 후속 수정·재개발은 새로운 `start_task()`를 호출해 신규 `task_id`를 발급받는다(부분 유일 인덱스는 활성 상태 3개만 제약하므로 완료된 `feature_key`의 재개발 등록은 정상 허용된다).

```mermaid
stateDiagram-v2
    [*] --> IN_PROGRESS: start_task() [예약 획득, version=1]
    IN_PROGRESS --> PAUSED: update_task(PAUSED) [본인/ADMIN, version++]
    PAUSED --> IN_PROGRESS: update_task(IN_PROGRESS) [본인, 예약 유지, version++]
    IN_PROGRESS --> STALE: Heartbeat 만료(24h) [Server Timer, 예약 유지, version++]
    PAUSED --> STALE: 장기 보류 만료(72h) [Server Timer, 예약 유지, version++]
    STALE --> IN_PROGRESS: resume [본인, 예약 유지, version++]
    STALE --> CANCELLED: cancel_task(RECLAIMED_STALE) [본인/ADMIN, 예약 해제, version++]
    IN_PROGRESS --> COMPLETED: complete_task() [본인/ADMIN, 예약 해제, version++]
    PAUSED --> COMPLETED: complete_task() [본인/ADMIN, 예약 해제, version++]
    IN_PROGRESS --> CANCELLED: cancel_task(USER_CANCEL / FAILED) [본인/ADMIN, 예약 해제, version++]
    PAUSED --> CANCELLED: cancel_task(USER_CANCEL / FAILED) [본인/ADMIN, 예약 해제, version++]
    COMPLETED --> [*]
    CANCELLED --> [*]
```

---

## 12. 동시성 및 충돌 방지 설계

### 12.1 세 가지 충돌 유형 및 MVP 대응 범위

| 충돌 유형 | 정의 | MVP 판정 방식 | 충돌 등급 |
|---|---|---|---|
| **1. 동일 작업 충돌** | 동일 프로젝트 내 활성 작업(`IN_PROGRESS`, `PAUSED`, `STALE`)과 동일한 `feature_key` 등록 시도 | DB Partial Unique Index (`(project_id, feature_key) WHERE status IN ('IN_PROGRESS','PAUSED','STALE')`) | **Hard Conflict (`409`)** — 무조건 거부 |
| **2. 개발 범위 충돌** | 동일·상위(조상)·하위(자손) 경로 또는 동일 `MODULE`/`API` 식별자 겹침 | `FOR NO KEY UPDATE` 잠금 하에서 `COLLATE "C"` 조상·하위 SQL 검사 | 기본 **Hard Conflict (`409`)**; 명시적 `override_soft_conflict=true`(허용 정책 설정 시)로 **Soft Conflict** 승인 및 감사 기록 |
| **3. 의미적 기능 충돌** | `Login API` vs `User Authentication` vs `Sign-in Endpoint`처럼 이름은 다르나 실질 기능이 중복 | **MVP 자동 판별 비대상** (`get_context()` 결과를 LLM과 개발자가 사전 검토하도록 유도, 한계 명시) | Advisory (인간/LLM 사전 판단) |

### 12.2 식별자 및 경로 정규화 규칙
- **Task ID**: 프로젝트별 단조 시퀀스 + ULID/UUID 내부 PK (`id UUID PRIMARY KEY`, 표시용 `display_id = 'TASK-0001'`).
- **Feature ID (`feature_key`)**: 소문자 영숫자 + 하이픈 정규화 (`^[a-z0-9]+(-[a-z0-9]+)*$`, 최대 64자). 공백/언더스코어는 하이픈으로 변환, 앞뒤 하이픈 제거.
- **Scope 정의**: `scope_type` ∈ `{PATH, MODULE, API}` (최소 1개, 최대 30개).
- **경로 정규화 (`PATH`)**:
  1. 백슬래시(`\`) → 슬래시(`/`) 변환
  2. 앞뒤 공백 제거, 선행 `./` 및 후행 `/` 제거, 연속 `//` → `/` 축약
  3. **Path Traversal 차단**: `..` 세그먼트 포함, 절대 경로(`/` 시작 또는 Windows 드라이브 `C:` 패턴), NULL 바이트(`\0`), 제어문자 포함 시 즉시 `400 INVALID_SCOPE_PATH` 거부
  4. 루트 전체 예약(`.`)은 `ADMIN` 외 금지 (`400 SCOPE_TOO_BROAD`)
  5. 대소문자 정책: 저장소 파일시스템 호환성을 위해 기본 **원본 대소문자 보존 + `COLLATE "C"` 바이트 비교** (대소문자 비구분 저장소는 프로젝트 설정 `case_insensitive_paths=true` 시 소문자 정규화).

### 12.3 경로 충돌 검사 알고리즘 (조상·하위·동일)

두 정규화 경로 $A, B$가 충돌하는 필요충분조건은 다음과 같다:
1. **동일 경로**: $A = B$
2. **조상 충돌 ($B$가 $A$의 상위 디렉터리)**: $B \in \text{Ancestors}(A)$ (예: $A=\text{"backend/auth/service.rs"}$일 때 $\text{Ancestors}(A) = [\text{"backend"}, \text{"backend/auth"}, \text{"backend/auth/service.rs"}]$)
3. **하위 충돌 ($B$가 $A$의 하위 파일/디렉터리)**: $B$가 $A + \text{"/"}$로 시작함. ASCII 코드에서 `'/' = 47`, `'0' = 48`이므로 **`COLLATE "C"` 정렬 하에서** 다음 범위 조건과 수학적으로 동치다:
   $$B \ge (A \mathbin{\|} \text{'/'}) \;\land\; B < (A \mathbin{\|} \text{'0'})$$
   - 장점: `LIKE` 와일드카드(`%`, `_`) 이스케이프 취약점이 원천 제거되며, B-tree 인덱스 `(project_id, normalized_path COLLATE "C") WHERE scope_type = 'PATH' AND is_active = true`를 100% Index Range Scan으로 활용한다.

### 12.4 동시 작업 등록 원자성 증명 및 락 전략 비교

| 락 전략 | 장점 | 단점 / 리스크 | 채택 여부 |
|---|---|---|---|
| **트랜잭션만 사용 (`READ COMMITTED`)** | 구현 단순 | 두 트랜잭션이 동시에 0건 조회 후 모두 INSERT -> **Race Condition 발생 (충돌 누락)** | **불가** |
| **`SERIALIZABLE` 격리 수준** | 논리적 직렬화 보장 | `40001 serialization_failure` 빈발로 애플리케이션 재시도 루프 복잡, 읽기 쿼리까지 SIREAD 락 경합 | **미채택** |
| **`pg_advisory_xact_lock(hash(project_id))`** | 테이블 락 없음 | 64-bit 해시 충돌 가능성, `projects` 존재 여부 및 `recovery_state` 확인 쿼리가 별도로 필요 | **대안** |
| **`SELECT ... FROM projects WHERE id = $1 FOR NO KEY UPDATE` (채택)** | 해시 충돌 0%, `projects` 존재·`recovery_state`·`context_version` 확인을 1회 쿼리로 통합, **`FOR NO KEY UPDATE`는 자식 테이블 FK의 `FOR KEY SHARE`와 비충돌** -> 데드락 최소화, 읽기 전용 `get_context`는 MVCC로 비차단 | 동일 프로젝트 내 쓰기 요청은 직렬화됨 (소규모 팀 초당 ≤10건에서 지연 < 5ms로 무시 가능) | **최종 채택** |

#### 원자성 증명 (동시 2개 클라이언트 시나리오)
1. Client A(`scope=["backend/auth"]`)와 Client B(`scope=["backend/auth/service.rs"]`)가 동시에 `start_task`를 호출한다.
2. 두 요청 모두 `BEGIN` (`READ COMMITTED`) 후 **첫 번째 문장**으로 `SELECT id, context_version, recovery_state FROM projects WHERE id = $1 FOR NO KEY UPDATE`를 실행한다.
3. PostgreSQL 행 락에 의해 Tx A가 먼저 락을 획득하고, Tx B는 해당 행에서 블로킹된다.
4. Tx A는 별도 SQL 문장으로 조상·하위 충돌 검사(0건) → `INSERT tasks` → `INSERT task_scopes(is_active=true)` → `UPDATE projects SET context_version = context_version + 1` → `COMMIT`을 완료하고 락을 해제한다.
5. `READ COMMITTED`에서 각 SQL 문장은 **실행 시점의 최신 커밋 스냅샷**을 본다. 따라서 락을 획득한 Tx B가 실행하는 다음 문장(충돌 검사 SQL)은 Tx A가 방금 커밋한 `backend/auth` 레코드를 **반드시 관측**하여 `409 Conflict`를 반환하고 롤백한다.
6. **Deadlock 방지 규칙**: 모든 쓰기 트랜잭션은 락 획득 순서를 항상 **`projects` (`FOR NO KEY UPDATE`) → `tasks` → `task_scopes` → `task_events` → `idempotency_keys`** 순으로 엄격히 고정한다.

### 12.5 Hard Conflict vs Soft Conflict 및 예외 처리
- **Hard Conflict (`409 CONFLICT`)**:
  - 동일 `feature_key` 중복 (`FEATURE_ALREADY_ACTIVE`)
  - 활성 작업(`IN_PROGRESS`, `PAUSED`, `STALE`)의 `scope`와 겹침 (`SCOPE_OVERLAP`)
  - 작업 등록을 즉시 거부하고 `conflicting_tasks` 상세 배열(작업 ID, 소유자, 상태, 겹치는 경로)을 반환한다.
- **Soft Conflict (`409 SOFT_CONFLICT_REQUIRES_CONFIRMATION` -> 명시 승인 시 `201`)**:
  - 프로젝트 설정에서 공유 수정 허용 파일(예: `Cargo.toml`, `package.json`, `migrations/`)을 `soft_conflict_patterns`로 지정한 경우에만 적용한다.
  - 최초 요청 시 충돌 경고를 반환하며, 개발자가 `acknowledge_soft_conflict: true` + `override_reason`을 명시해 재요청하면 예약을 허용하되 `task_events`에 `SOFT_CONFLICT_OVERRIDDEN` 감사 이벤트를 기록한다. (Hard Conflict 경로는 이 플래그로 우회 불가)
- **작업 범위 변경 처리 (`update_task`)**:
  - 범위 축소는 즉시 허용. 범위 추가는 `start_task`와 동일한 `FOR NO KEY UPDATE` 잠금 및 조상·하위 충돌 검사를 수행하며, 충돌 시 변경 전체를 롤백(`409`)한다.

### 12.6 Idempotency 처리
- 모든 쓰기 요청(`start_task`, `complete_task`, `update_task`, `cancel_task`)은 `idempotency_key`(클라이언트 생성 UUID v7 권장, 최대 128자)를 필수 파라미터(REST 헤더 `Idempotency-Key` 또는 MCP 인자)로 받는다.
- 서버는 요청 정규화 페이로드의 `SHA-256` 해시(`request_hash`)를 계산해 `(project_id, member_id, idempotency_key)`를 조회한다:
  - **미존재**: 정상 처리 후 응답 상태코드와 본문을 `idempotency_keys`에 동일 트랜잭션으로 저장.
  - **존재 + `request_hash` 일치**: 재실행 없이 저장된 기존 응답을 그대로 반환 (네트워크 재전송 안전).
  - **존재 + `request_hash` 불일치**: `422 IDEMPOTENCY_KEY_CONFLICT` 반환 (키 오용 방지).
- 클라이언트는 `start_task` 전송 직전 `idempotency_key`를 로컬에 먼저 기록(Write-Ahead)하여 응답 유실 시 동일 키로 안전하게 재시도·대조한다.

---

## 13. MCP Tool 명세

- **프로토콜 및 전송 방식**: MCP 최신 공식 **Streamable HTTP** (`/mcp` 단일 엔드포인트: `POST` JSON-RPC 요청, 선택적 `GET` SSE 스트림, `DELETE` 세션 종료). 로컬 전용 클라이언트를 위해 경량 STDIO↔HTTP 브리지 어댑터(`tcrs-mcp-proxy`)를 선택 제공한다.
- **인증 및 세션 바인딩**: 모든 `/mcp` 요청에 `Authorization: Bearer <tcrs_api_key>` 필수 검증. `Mcp-Session-Id`는 발급 시점의 `(project_id, member_id, role)`에 바인딩하며, 교차 세션 사용 및 허용되지 않은 `Origin` 헤더 요청을 `403`으로 차단한다.
- **중요 주의사항**: `check_conflict`는 참고용(Advisory)이며 예약 성공을 보장하지 않는다(TOCTOU). 최종 충돌 검사는 반드시 `start_task` 내부의 `FOR NO KEY UPDATE` 트랜잭션에서 수행한다.

### 13.1 핵심 MCP Tools (MVP P0/P1)

| Tool Name | 우선순위 | 설명 | 인증/권한 | Idempotency |
|---|---|---|---|---|
| `get_context` | **P0** | 프로젝트 최신 공유 컨텍스트(활성 작업 + 최근 완료 + 버전 + Fallback URL) 조회 | `READONLY` 이상 | 읽기 전용 (안전) |
| `get_task` | **P0** | 특정 `task_id`의 상세 정보 및 최근 이벤트 이력 조회 | `READONLY` 이상 | 읽기 전용 (안전) |
| `start_task` | **P0** | 충돌 검사 후 원자적 작업 시작 등록 | `MEMBER` 이상 | `idempotency_key` 필수 |
| `complete_task` | **P0** | 개발 완료 등록 및 예약 해제 | 소유자 또는 `ADMIN` | `idempotency_key` 필수 |
| `update_task` | **P0** | Heartbeat 갱신, `PAUSED`↔`IN_PROGRESS` 전환, `scope` 확장/축소 | 소유자 또는 `ADMIN` | `idempotency_key` 필수 |
| `cancel_task` | **P0** | 작업 취소, 실패 종료(`FAILED`), `STALE` 명시적 회수 및 예약 해제 | 소유자 또는 `ADMIN` | `idempotency_key` 필수 |
| `check_conflict` | **P1** | 등록 전 사전 충돌 참고 점검 (**예약 보장 불가**) | `READONLY` 이상 | 읽기 전용 (안전) |

#### 선택적 확장 Tools (P2 — Phase 5)
- `get_active_tasks`, `get_completed_tasks`, `get_context_version`, `get_context_diff(from_version, to_version)` — MVP에서는 `get_context` 필터 파라미터(`include_completed`, `scope_prefix`, `cursor`)로 기능을 포괄하여 Tool 표면을 최소화한다.

### 13.2 주요 Tool 상세 계약 (Input/Output JSON Schema & 에러 코드)

#### 1) `get_context`
- **Input Schema**:
  ```json
  {
    "type": "object",
    "properties": {
      "project_id": { "type": "string", "description": "생략 시 API Key에 바인딩된 기본 프로젝트 사용" },
      "scope_prefix": { "type": "string", "maxLength": 256 },
      "include_completed": { "type": "boolean", "default": true },
      "since_hours": { "type": "integer", "minimum": 1, "maximum": 168, "default": 24 },
      "completed_limit": { "type": "integer", "minimum": 0, "maximum": 50, "default": 10 },
      "as_of_context_version": { "type": "integer", "minimum": 1 },
      "cursor": { "type": "string" }
    },
    "additionalProperties": false
  }
  ```
- **Output**: 10.4절의 공유 컨텍스트 JSON 구조 반환.
- **Error Codes**: `UNAUTHORIZED`, `FORBIDDEN_PROJECT`, `INVALID_INPUT`, `RATE_LIMITED`, `INTERNAL_ERROR`.

#### 2) `start_task`
- **Input Schema**:
  ```json
  {
    "type": "object",
    "required": ["idempotency_key", "feature_key", "feature_title", "scope", "agent_client"],
    "properties": {
      "idempotency_key": { "type": "string", "minLength": 8, "maxLength": 128 },
      "project_id": { "type": "string" },
      "feature_key": { "type": "string", "pattern": "^[a-z0-9]+(-[a-z0-9]+)*$", "maxLength": 64 },
      "feature_title": { "type": "string", "minLength": 1, "maxLength": 120 },
      "scope": {
        "type": "array",
        "minItems": 1,
        "maxItems": 30,
        "items": {
          "type": "object",
          "required": ["type", "path"],
          "properties": {
            "type": { "type": "string", "enum": ["PATH", "MODULE", "API"] },
            "path": { "type": "string", "minLength": 1, "maxLength": 256 }
          }
        }
      },
      "agent_client": { "type": "string", "maxLength": 64 },
      "agent_model": { "type": "string", "maxLength": 64 },
      "git_branch": { "type": "string", "maxLength": 128 },
      "acknowledge_soft_conflict": { "type": "boolean", "default": false },
      "override_reason": { "type": "string", "maxLength": 200 }
    },
    "additionalProperties": false
  }
  ```
- **Success Output**:
  ```json
  {
    "task_id": "TASK-0042",
    "task_version": 1,
    "status": "IN_PROGRESS",
    "server_epoch": "ep_019b53e0-7c2a-7000-8000-000000000001",
    "context_version": 43,
    "started_at": "2026-12-25T05:10:00Z",
    "warnings": []
  }
  ```
- **Failure Output (충돌 예시)**:
  ```json
  {
    "error": {
      "code": "SCOPE_OVERLAP",
      "message": "요청한 개발 범위가 기존 활성 작업과 충돌합니다.",
      "retryable": false,
      "details": {
        "conflicting_tasks": [
          {
            "task_id": "TASK-0001",
            "member_name": "Alice",
            "status": "IN_PROGRESS",
            "feature_key": "auth-login-api",
            "conflicting_scope": "backend/auth",
            "requested_scope": "backend/auth/service.rs",
            "conflict_kind": "ANCESTOR_OVERLAP"
          }
        ]
      }
    }
  }
  ```
- **Error Codes**: `FEATURE_ALREADY_ACTIVE` (409), `SCOPE_OVERLAP` (409), `SOFT_CONFLICT_REQUIRES_CONFIRMATION` (409), `INVALID_SCOPE_PATH` (400), `ACTIVE_TASK_LIMIT_EXCEEDED` (429), `IDEMPOTENCY_KEY_CONFLICT` (422), `PROJECT_RECONCILING` (503).

#### 3) `complete_task`
- **필수 파라미터**: `idempotency_key`, `task_id`, `expected_version`, `server_epoch`, `summary` (≤ 300자).
- **선택 파라미터**: `changed_files` (문자열 배열, ≤ 200), `git_branch`, `commit_hash`, `test_result` (`{status, summary}`).
- **Error Codes**: `TASK_NOT_FOUND` (404), `FORBIDDEN_NOT_OWNER` (403), `TASK_VERSION_MISMATCH` (409), `SERVER_EPOCH_MISMATCH` (409), `INVALID_STATE_TRANSITION` (409).

#### 4) `update_task` / `cancel_task` / `get_task` / `check_conflict`
- **`update_task`**: 필수 `idempotency_key`, `task_id`, `expected_version`, `server_epoch`; 선택 `status` (`IN_PROGRESS` | `PAUSED`), `add_scopes`, `remove_scopes`, `git_branch`, `heartbeat_only` (`boolean`). 성공 시 `task_version++` 반환.
- **`cancel_task`**: 필수 `idempotency_key`, `task_id`, `expected_version`, `server_epoch`, `termination_reason` (`USER_CANCEL` | `FAILED` | `RECLAIMED_STALE`), `cancel_reason` (≤ 200자). 성공 시 `is_active=false`, `task_version++`.
- **`get_task`**: 필수 `task_id`; 선택 `include_events` (기본 `false`, 최대 최근 20건).
- **`check_conflict`**: 필수 `feature_key`, `scope`; 출력 `{ "has_conflict": bool, "advisory_only": true, "conflicts": [...] }`.

---

## 14. REST API 명세

MCP와 REST API는 **동일한 `Application Service` (`TaskService`, `ContextService`, `AdminService`)와 동일한 에러 코드·멱등성·권한 정책**을 공유한다.

### 14.1 Endpoint 목록

| Method | Endpoint | 설명 | Auth / Role | 성공 코드 |
|---|---|---|---|---|
| `GET` | `/health` | 프로세스 생존 확인 (Liveness) | 내부 점검 전용, 인증 생략 | `200 OK` |
| `GET` | `/ready` | PostgreSQL 연결 및 마이그레이션 준비 확인 (Readiness) | 내부 점검 전용, 인증 생략 | `200 OK` / `503` |
| `GET` | `/api/v1/projects/{project_id}/context` | 공유 컨텍스트 조회 (`scope_prefix`, `since_hours`, `cursor` 쿼리) | `READONLY`+ | `200 OK` |
| `GET` | `/api/v1/projects/{project_id}/tasks` | 작업 목록 조회 (`status`, `member_id`, `limit`, `cursor`) | `READONLY`+ | `200 OK` |
| `GET` | `/api/v1/projects/{project_id}/tasks/{task_id}` | 단건 작업 상세 조회 | `READONLY`+ | `200 OK` |
| `POST` | `/api/v1/projects/{project_id}/tasks/check-conflict` | 사전 충돌 참고 점검 (`advisory_only: true`) | `READONLY`+ | `200 OK` |
| `POST` | `/api/v1/projects/{project_id}/tasks/start` | 원자적 작업 시작 등록 (`Idempotency-Key` 헤더 필수) | `MEMBER`+ | `201 Created` |
| `POST` | `/api/v1/projects/{project_id}/tasks/{task_id}/complete` | 개발 완료 등록 (`Idempotency-Key` 필수) | 소유자 / `ADMIN` | `200 OK` |
| `PATCH` | `/api/v1/projects/{project_id}/tasks/{task_id}` | 작업 상태/범위/Heartbeat 갱신 (`Idempotency-Key` 필수) | 소유자 / `ADMIN` | `200 OK` |
| `POST` | `/api/v1/projects/{project_id}/tasks/{task_id}/cancel` | 작업 취소/실패/STALE 회수 (`Idempotency-Key` 필수) | 소유자 / `ADMIN` | `200 OK` |
| `POST` | `/api/v1/projects/{project_id}/admin/reconcile-task` | `RECONCILING` 상태 중 관리자 전용 영수증 대조·재등록 | `ADMIN` 전용 | `200 OK` / `201` |
| `POST` | `/api/v1/projects/{project_id}/admin/recovery-state` | 프로젝트 `recovery_state` 전환 (`RECONCILING` -> `NORMAL`) | `ADMIN` 전용 | `200 OK` |

### 14.2 공통 정책 (에러, 버저닝, Rate Limit, Timeout, Retry)
- **통일 Error Response 형식**:
  ```json
  {
    "error": {
      "code": "SCOPE_OVERLAP",
      "message": "개발 범위 충돌이 감지되었습니다.",
      "request_id": "req_019b53e0-...",
      "retryable": false,
      "details": {}
    }
  }
  ```
- **HTTP Status 매핑**: `400` (입력/경로 오류), `401` (미인증/키 만료), `403` (타 프로젝트/타인 작업/Origin 위반), `404` (미존재), `409` (충돌/버전·에폭 불일치/상태 전이 위반), `422` (멱등성 키 페이로드 충돌), `429` (Rate Limit / 활성 작업 수 초과), `503` (DB 장애 / `PROJECT_RECONCILING`).
- **API Versioning**: URI 경로 기반 `/api/v1/...` + 응답 본문 `schema_version: "1.0"`.
- **Rate Limiting**: API Key당 읽기 60 req/min (burst 20), 쓰기 20 req/min (burst 5), `Retry-After` 헤더 반환.
- **Timeout & Retry**: 서버 요청 타임아웃 10초(DB 쿼리 5초). 클라이언트는 `429`, `502`, `503`, `504` 및 네트워크 타임아웃에 대해서만 동일 `Idempotency-Key`로 지수 백오프(0.5s -> 1s -> 2s, 최대 3회 + Jitter) 재시도한다. `400`/`403`/`409`/`422`는 절대 자동 재시도하지 않는다.

---

## 15. 이기종 LLM 연동 설계

> **[핵심 원칙]** 모든 LLM이 `AGENTS.md`를 자동으로 읽거나 MCP Tool을 강제 호출한다고 가정하지 않는다. `AGENTS.md`는 **협업 규칙 선언(Prompt-level Guidance)**이며, 실제 강제력(Enforcement)은 **Agent Hooks / CLI Wrapper / Client Adapter**가 보완한다.

### 15.1 플랫폼별 호환성 및 자동화 비교 매트릭스 (2026년 공식 기능 기준)

| AI 환경 | MCP 지원 | 원격 Streamable HTTP | `AGENTS.md` 자동 인식 | 별도 지침 파일 | Tool Calling | Session/Tool Hooks | 시작 전 자동 호출 | 완료 후 자동 호출 | Client Adapter 필요 | 자동화 수준 | 주요 제약사항 |
|---|---|---|---|---|---|---|---|---|---|---|---|
| **Claude Code** | 예 (네이티브) | **예** (`http`/`streamable-http`) | 포인터(`CLAUDE.md` `@AGENTS.md`) 권장 | `CLAUDE.md` (1줄 포인터) | 예 | **예** (`SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`, MCP 훅 연동) | **높음** (`PreToolUse` 편집 전 차단 가능) | **중간** (`Stop`은 세션 종료이므로 오완료 주의, 확인 후 보고) | 불필요 (Hook 스크립트 선택) | **상** | `Stop` 훅에서 무조건 `complete_task` 호출 시 미완성 오보고 위험 |
| **OpenAI Codex CLI** | 예 (네이티브) | **예** (`http`/`streamable-http`) | **예** (네이티브) | 불필요 | 예 | **예** (`.codex/hooks.json`, 비동기·MCP 연동) | **높음** (Hook + `AGENTS.md`) | **중간** (완료 시점 명시 필요) | 불필요 (Hook 스크립트 선택) | **상** | 샌드박스 모드에서 원격 HTTP 아웃바운드 허용 설정 필요 |
| **Gemini CLI** | 예 (네이티브) | **예** (`httpUrl` / Streamable HTTP) | **예** (또는 `GEMINI.md` 포인터) | 선택 (`GEMINI.md`) | 예 | **예** (`BeforeTool`, `AfterTool` stdin/stdout JSON `allow`/`deny`) | **높음** (`BeforeTool` 차단 가능) | **중간** | 불필요 | **상** | 훅 스크립트 JSON 규격 준수 필요 |
| **Cursor** | 예 (네이티브) | **예** | **예** (및 `.cursor/rules/`) | 선택 (`.cursor/rules/tcrs.mdc`) | 예 | **예** (`.cursor/hooks.json`) | **중~상** | **중간** | 불필요 | **중~상** | IDE GUI 수동 편집은 훅 우회 가능 |
| **Orca 등 Agent 관리 플랫폼** | 예 (호스트/워커별 설정) | **예** | **예** | 플랫폼 프롬프트 연동 | 예 | **예** (워크플로우/태스크 라이프사이클) | **높음** | **높음** (Task 완료 훅과 결합) | 불필요 | **상** | 워크트리/워커별 API Key 환경변수 주입 필요 |
| **Ollama 기반 Local LLM** | 클라이언트 의존 (자체 미내장) | 클라이언트 의존 | 아니오 | 시스템 프롬프트 주입 | 모델별 상이 (소형 모델 불안정) | 아니오 | **불가 (단독)** -> Adapter 필수 | **불가 (단독)** -> Adapter 필수 | **필수** (`tcrs-cli` Wrapper / MCP Bridge) | **하~중** | 소형 모델의 JSON 스키마 위반·지침 무시 빈번 |
| **독립 LLM API Client** | SDK 연동 시 가능 | 가능 | 아니오 | 개발자 코드에서 로드 | 모델별 지원 | 아니오 | **높음** (코드 레벨 강제) | **높음** (코드 레벨 강제) | **필수** (REST SDK 직접 호출) | **상** | 애플리케이션 코드에 TCRS 호출 직접 통합 필요 |

### 15.2 자동 기록 강제 메커니즘 비교

| 방식 | 강제력 | 도입 난이도 | 장점 | 한계 | TCRS 권장 역할 |
|---|---|---|---|---|---|
| **Prompt-based (`AGENTS.md`)** | 낮음 (LLM 무시 가능) | 매우 낮음 | 벤더 중립, 즉시 적용 | 컨텍스트 길어지면 준수율 하락 | **기본 표준 지침 (필수)** |
| **Agent Hooks (`PreToolUse`/`BeforeTool`)** | **높음** (파일 편집 도구 실행 전 로컬 영수증 유무 검사·차단) | 중간 | `start_task` 미등록 상태에서 코드 편집을 기술적으로 차단 가능 | 도구별 훅 포맷 상이, 수동 편집 미차단 | **MVP 권장 보완책 (P1)** |
| **CLI Wrapper (`tcrs run ...`)** | 높음 | 낮음~중간 | 로컬 LLM/비MCP 도구도 시작·완료 강제 가능 | 개발자가 래퍼를 통해 실행해야 함 | **Ollama/로컬 LLM용 (P1)** |
| **Client Adapter (STDIO↔HTTP Proxy)** | 중간 | 중간 | 원격 HTTP 미지원 구형 MCP 클라이언트를 중앙 서버에 연결 | 로컬 프로세스 배포 필요 | **레거시 STDIO 클라이언트용 (P1)** |
| **MCP Tool Calling** | 중간 | 낮음 | 표준 프로토콜, 모델이 자연스럽게 호출 | 호출 자체는 LLM 판단에 의존 | **핵심 인터페이스 (P0)** |

### 15.3 MVP 실증 검증 환경 (최소 2개 이기종 환경 선정)
1. **환경 1: Claude Code** (Streamable HTTP MCP + `CLAUDE.md` `@AGENTS.md` 포인터 + `PreToolUse` 가드 훅 검증)
2. **환경 2: OpenAI Codex CLI** (Streamable HTTP MCP + `AGENTS.md` 네이티브 + `.codex/hooks.json` 검증)

#### MVP 이기종 연동 수용 기준 (Acceptance Criteria — Round 2 합의)
- **AC-INTEROP-01**: Claude Code와 Codex CLI가 동일 프로젝트의 겹치는 `scope`로 동시 `start_task` 호출 시 정확히 1개만 성공하고 나머지는 `409`와 상대방 작업 정보를 수신한다.
- **AC-INTEROP-02**: `start_task` 응답 유실 시나리오에서 동일 `idempotency_key` 재전송 시 중복 작업 없이 동일 `task_id`를 반환한다.
- **AC-INTEROP-03**: 훅이 비활성화된 환경에서도 `AGENTS.md` 지침 + MCP Tool만으로 정상 시작/완료 워크플로우가 동작한다.
- **AC-INTEROP-04**: 한쪽 CLI 세션을 강제 종료(`SIGKILL`)해도 예약이 유지되고 타임아웃 후 `STALE`로 전환된다.
- **AC-INTEROP-05**: 단순 세션 종료(`Stop` 훅)만으로 미완성 작업이 자동 `COMPLETED` 처리되지 않음을 검증한다.
- **AC-INTEROP-06**: MCP Tool과 REST API에서 동일한 `idempotency_key` 및 에러 코드 동작이 100% 일치함을 검증한다.

---

## 16. `AGENTS.md` 명세

실제 프로젝트 루트에 배치된 [AGENTS.md](file:///Users/cov4/orca/workspaces/Huginn/main/AGENTS.md)가 본 명세서의 표준 초안이며, 다음 4대 행동 섹션과 신뢰 경계 원칙을 포함한다:
1. **Before Development**: 프로젝트 식별 → `get_context()` 조회 → `feature_key`/`scope` 정의 → (선택) `check_conflict()` → `idempotency_key` 로컬 기록 → `start_task()` 성공 확인 후 착수.
2. **During Development**: 예약 `scope` 준수, 범위 확장 시 수정 전 `update_task()` 선승인, 타인 작업 수정 금지, 장기 작업 Heartbeat 갱신.
3. **After Development**: 실제 완료 확인(`Stop` 오완료 방지) 후 `summary`, `changed_files`, Git 정보, 테스트 결과와 함께 `complete_task()` 호출.
4. **On Failure**: 서버 장애/`PROJECT_RECONCILING` 시 신규 예약 금지, 단기 Presigned URL로 읽기 전용 Fallback 조회 및 백업 경과 시각 고지, 완료 보고 실패 시 재시도 및 `~/.tcrs/pending-completions/` 로컬 큐잉.

### 다중 플랫폼 행동 지침 중복 최소화 전략
- **단일 원본 (SSOT)**: 저장소 루트의 `AGENTS.md`만 직접 편집한다.
- **Claude Code (`CLAUDE.md`)**: 규칙을 복제하지 않고 `@AGENTS.md` 1줄 포인터(또는 3줄 이내 참조)만 둔다.
- **Cursor (`.cursor/rules/tcrs.mdc`) / 기타**: 포인터를 지원하지 않는 환경은 `scripts/sync-agent-rules.sh` 스크립트로 `AGENTS.md`에서 자동 생성하고, CI에서 `git diff --exit-code`로 드리프트를 차단한다.


---

## 17. 데이터베이스 설계

### 17.1 MVP 최소 스키마 vs 확장 스키마 구분
- **MVP 필수 테이블 (9개)**: `projects`, `members`, `project_members`, `api_credentials`, `tasks`, `task_scopes`, `task_events`, `idempotency_keys`, `backup_history`.
- **생략/통합된 후보 테이블**: `context_versions`는 별도 테이블 대신 `projects.context_version` (현재 최신 버전) + `task_events.context_version` (이력)으로 통합하여 조인·쓰기 비용을 줄였다.
- **확장 스키마 (P2 — Phase 5)**: `task_dependencies` (다대다 작업 의존성 그래프), `outbox_events` (이벤트 기반 클라우드 스냅샷 도입 시), `webhook_deliveries` (GitHub/Slack 연동).

### 17.2 ERD (Entity Relationship Diagram)

```mermaid
erDiagram
    projects ||--o{ project_members : "has"
    members ||--o{ project_members : "joins"
    project_members ||--o{ api_credentials : "authenticates"
    projects ||--o{ tasks : "contains"
    project_members ||--o{ tasks : "owns"
    tasks ||--o{ task_scopes : "reserves"
    tasks ||--o{ task_events : "records"
    projects ||--o{ idempotency_keys : "guards"
    backup_history {
        uuid id PK
        text backup_id UK
        text status
        text sha256
    }

    projects {
        uuid id PK
        text slug UK
        text name
        bigint context_version
        text server_epoch
        text recovery_state
        bigint next_task_seq
    }
    members {
        uuid id PK
        text external_key UK
        text display_name
        text email
    }
    project_members {
        uuid project_id PK
        uuid member_id PK
        text role
    }
    api_credentials {
        uuid id PK
        uuid project_id FK
        uuid member_id FK
        text key_prefix
        bytea key_hmac UK
        timestamptz expires_at
        timestamptz revoked_at
    }
    tasks {
        uuid id PK
        uuid project_id FK
        text display_id
        uuid member_id FK
        text feature_key
        text feature_title
        text status
        bigint version
        text verification_level
        text termination_reason
        timestamptz last_heartbeat_at
    }
    task_scopes {
        uuid id PK
        uuid project_id FK
        uuid task_id FK
        text scope_type
        text normalized_path
        boolean is_active
    }
    task_events {
        bigint id PK
        uuid project_id FK
        uuid task_id FK
        uuid actor_member_id FK
        text event_type
        bigint context_version
        jsonb payload
    }
    idempotency_keys {
        uuid project_id PK
        uuid member_id PK
        text key PK
        bytea request_hash
        smallint response_status
        jsonb response_body
    }
```

### 17.3 PostgreSQL DDL (MVP 핵심 마이그레이션 `0001_init.sql`)

```sql
-- PostgreSQL 16 / 17 기준
CREATE EXTENSION IF NOT EXISTS pgcrypto;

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
    created_at              TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
    updated_at              TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC')
);

-- 2. members: 팀원 전역 식별자
CREATE TABLE members (
    id              UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    external_key    TEXT NOT NULL UNIQUE CHECK (char_length(external_key) BETWEEN 1 AND 64),
    display_name    TEXT NOT NULL CHECK (char_length(display_name) BETWEEN 1 AND 80),
    email           TEXT UNIQUE,
    is_active       BOOLEAN NOT NULL DEFAULT TRUE,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC')
);

-- 3. project_members: 프로젝트별 RBAC 및 격리 기준
CREATE TABLE project_members (
    project_id      UUID NOT NULL REFERENCES projects(id) ON DELETE RESTRICT,
    member_id       UUID NOT NULL REFERENCES members(id) ON DELETE RESTRICT,
    role            TEXT NOT NULL CHECK (role IN ('ADMIN', 'MEMBER', 'READONLY')),
    created_at      TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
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
    created_at      TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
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
    started_at          TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
    last_heartbeat_at   TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
    completed_at        TIMESTAMPTZ,
    updated_at          TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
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
    created_at          TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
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
    actor_member_id     UUID NOT NULL REFERENCES members(id) ON DELETE RESTRICT,
    event_type          TEXT NOT NULL,
    context_version     BIGINT NOT NULL,
    payload             JSONB NOT NULL DEFAULT '{}'::jsonb,
    created_at          TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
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
    created_at          TIMESTAMPTZ NOT NULL DEFAULT (NOW() AT TIME ZONE 'UTC'),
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
```

### 17.4 핵심 SQL: 충돌 검사 및 원자적 작업 등록 트랜잭션

```sql
-- [start_task Transaction] Isolation: READ COMMITTED
BEGIN;

-- 1) 프로젝트 행 락 선행 획득 (FOR NO KEY UPDATE: 자식 FK의 FOR KEY SHARE와 비충돌)
SELECT id, context_version, next_task_seq, server_epoch, recovery_state
FROM projects
WHERE id = $1
FOR NO KEY UPDATE;
-- 앱 검증: recovery_state == 'NORMAL' 확인 (아니면 ROLLBACK + 503 PROJECT_RECONCILING)

-- 2) Idempotency 키 확인 (존재 시 request_hash 비교 후 캐시 응답 반환 또는 422)
SELECT request_hash, response_status, response_body
FROM idempotency_keys
WHERE project_id = $1 AND member_id = $2 AND key = $3;

-- 3) 경로 충돌 검사 (별도 문장 -> 락 이후 최신 커밋 스냅샷 가시성 보장)
--    $ancestors: 앱이 생성한 조상 경로 배열 (예: ['backend', 'backend/auth', 'backend/auth/service.rs'])
--    $p: 요청 정규화 경로 (예: 'backend/auth/service.rs')
SELECT ts.task_id, t.display_id, t.member_id, t.status, t.feature_key, ts.normalized_path
FROM task_scopes ts
JOIN tasks t ON t.project_id = ts.project_id AND t.id = ts.task_id
WHERE ts.project_id = $1
  AND ts.scope_type = 'PATH'
  AND ts.is_active = TRUE
  AND (
        ts.normalized_path COLLATE "C" = ANY($ancestors::text[])
     OR (ts.normalized_path COLLATE "C" >= ($p || '/') COLLATE "C"
         AND ts.normalized_path COLLATE "C" < ($p || '0') COLLATE "C")
  );
-- 1건 이상 반환 시 Hard Conflict 판정 -> ROLLBACK + 409 SCOPE_OVERLAP

-- 4) 작업 등록, 범위 등록, 버전 증가, 이벤트 및 멱등성 키 저장
INSERT INTO tasks (id, project_id, display_id, member_id, agent_client, feature_key, feature_title, status, version)
VALUES ($task_id, $1, $display_id, $2, $agent_client, $feature_key, $feature_title, 'IN_PROGRESS', 1);

INSERT INTO task_scopes (project_id, task_id, scope_type, normalized_path, is_active)
SELECT $1, $task_id, unnest($scope_types::text[]), unnest($scope_paths::text[]), TRUE;

UPDATE projects
SET context_version = context_version + 1,
    next_task_seq = next_task_seq + 1,
    updated_at = NOW() AT TIME ZONE 'UTC'
WHERE id = $1
RETURNING context_version;

INSERT INTO task_events (project_id, task_id, actor_member_id, event_type, context_version, payload)
VALUES ($1, $task_id, $2, 'TASK_STARTED', $new_ctx_ver, $event_payload);

INSERT INTO idempotency_keys (project_id, member_id, key, request_hash, response_status, response_body)
VALUES ($1, $2, $3, $req_hash, 201, $resp_json);

COMMIT;
```

### 17.5 프로젝트별 데이터 격리 및 정규화 vs JSONB 평가
- **프로젝트 격리 (Defense-in-Depth)**:
  1. 애플리케이션 레이어: 모든 Repository 메서드는 인증 컨텍스트의 `project_id`를 강제 인자로 수신.
  2. DB 스키마 레이어: 복합 FK `(project_id, member_id)`, `(project_id, task_id)`로 서로 다른 프로젝트 레코드 간 참조를 물리적으로 차단.
  3. 선택적 RLS(Row-Level Security): Phase 2 이후 `SET LOCAL app.current_project_id = ...` 정책으로 다중 테넌트 방어층 추가 가능.
- **정규화 vs JSONB 비교**:
  - `tasks`, `task_scopes`는 **엄격한 정규화** 채택 -> Partial Unique Index, `COLLATE "C"` B-tree 범위 스캔, 복합 FK를 활용하기 위함.
  - `changed_files`, `test_result`, `task_events.payload`, `idempotency_keys.response_body`는 **JSONB** 채택 -> 조회 시 검색 키가 아니며 유연한 메타데이터 확장에 유리.
- **삭제 정책**: `projects`, `members`, `tasks`, `task_events`는 물리 삭제(`DELETE`) 금지(`ON DELETE RESTRICT`), 감사 추적 보존. `idempotency_keys`만 24~72시간 경과 후 주기 정리.

---

## 18. 백업 및 장애 복구 설계

### 18.1 정기 백업 아키텍처 (3시간 주기, 일 8회)
- **프로세스 분리**: `context-server`와 별도 컨테이너(`backup-worker`)로 실행하여 메모리/I/O 간섭 차단.
- **일관된 논리 시점(Consistent Snapshot) 보장**:
  1. `backup-worker`가 PostgreSQL에 전용 커넥션을 열고 `BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY;` 실행.
  2. `SELECT pg_export_snapshot();`로 `snapshot_id` 획득 (**트랜잭션 유지 상태**).
  3. 동일 트랜잭션 내에서 활성 프로젝트별 `context.json`을 추출(민감정보 미포함).
  4. 별도 서브프로세스로 `pg_dump --format=custom --compress=6 --snapshot=<snapshot_id> --exclude-table-data=api_credentials --exclude-table-data=idempotency_keys -f /tmp/backup/database.dump` 실행 (동일 DB 롤 사용).
  5. `pg_dump` 완료 후 `COMMIT;`으로 스냅샷 트랜잭션 해제.
  6. 결과적으로 `database.dump`와 모든 프로젝트의 `context.json`이 **완벽히 동일한 MVCC 논리 시점(`context_version`)**을 반영한다.
- **민감정보 정책**: `api_credentials` 테이블 데이터는 백업에서 **제외**한다. 이는 (a) 백업 파일 유출 시 자격증명 노출 차단, (b) 백업 시점 이후 폐기(`revoked`)된 키가 복구 시 부활하는 보안 사고 방지를 위함이다. 복구 시 관리자가 Bootstrap CLI로 키를 재발급한다. DB 비밀번호·`SERVER_PEPPER`·S3 키 등 환경변수는 백업 대상에 절대 포함하지 않는다.
- **보존 기간 비교 및 초기 정책 제안**:

| 보존 기간 | 백업 본수 (일 8회) | 예상 저장량 (DB 100MB 압축 20MB 가정) | 적합성 |
|---|---|---|---|
| **7일** | 56본 | ~1.1 GB | 단기 장애 복구만 가능, 지연 발견된 논리 손상 복구 취약 |
| **14일 (MVP 권장)** | **112본** | **~2.2 GB** | 비용 무시 수준(<$0.05/월) + 2주 스프린트 단위 이력 확보 |
| **30일** | 240본 | ~4.8 GB | 감사 요구가 높은 팀에 적합 (Lifecycle Rule로 14일 이후 일 1회만 보존 확장 가능) |

### 18.2 클라우드 오브젝트 스토리지 후보군 비교 (2026년 공식 자료 기준)

| 평가 기준 | Cloudflare R2 (1순위 추천) | Backblaze B2 (2순위 추천) | AWS S3 Standard | Google Cloud Storage |
|---|---|---|---|---|
| **저장 비용** | ~$0.0185 / GB-월 | **~$0.00695 / GB-월** ($6.95/TB) | ~$0.023 / GB-월 (us-east-1) | ~$0.020~0.026 / GB-월 |
| **데이터 전송(Egress)** | **$0.00 (무료)** | 저장량의 **3배까지 무료** (초과 $0.01/GB) | ~$0.09 / GB (100GB 무료 후) | ~$0.12 / GB |
| **API 요청 비용** | Class A $4.50/M, Class B $0.36/M | **표준 API 거의 무료** | ~$0.005 / 1,000 PUT | Class A/B 1만건당 과금 |
| **Rust `aws-sdk-s3` 연동** | 우수 (Custom Endpoint) | 우수 (S3 Compatible API) | 네이티브 최고 | XML API 호환 (일부 차이) |
| **S3 호환성** | 높음 (Multipart, Presigned URL 지원; 일부 고급 WORM 제한) | 높음 (S3 API 표준 지원) | 100% 기준 | 부분 호환 (XML API) |
| **Lifecycle / Versioning** | 지원 | 지원 | 완벽 지원 | 완벽 지원 |
| **접근 권한 관리** | 버킷 단위 API 토큰 (**일반 토큰은 prefix 제한 미지원** -> Presigned URL 사용) | 버킷/프리픽스 Application Key 지원 | 세밀한 IAM Policy | GCP IAM |
| **데이터 암호화** | TLS + SSE-S3 기본 | TLS + SSE-B2/SSE-C | TLS + SSE-S3/KMS | TLS + Google-managed/CMEK |
| **서비스 종속성** | 낮음 (S3 API 표준) | 낮음 (S3 API 표준) | 낮음~중간 | 중간 |
| **MVP 추천도** | **1순위** (Fallback 조회 Egress 0원, 운영 단순) | **2순위** (최저 저장비 + 무료 API) | AWS 기존 인프라 보유 팀 한정 | GCP 기존 인프라 보유 팀 한정 |

### 18.3 백업 데이터 구성 및 Manifest 스키마

```text
s3://<bucket>/
├── backups/
│   └── 2026-12-25T03-00-00Z/
│       ├── database.dump
│       ├── projects/
│       │   └── <project_id>/context.json
│       ├── manifest.json
│       └── checksum.sha256
└── projects/
    └── <project_id>/
        └── latest/
            ├── context.json        # Fallback Presigned URL 대상 (원자적 PUT 덮어쓰기)
            └── manifest.json
```

`manifest.json` 필수 필드: `backup_id`, `schema_version`, `server_epoch`, `context_versions` (프로젝트별 매핑), `backup_started_at`, `backup_completed_at`, `database_version` (e.g. `17.2`), `files` (경로·`size_bytes`·`sha256`), `status` (`SUCCESS`).

### 18.4 이벤트 기반 추가 백업 평가 (P2 선택적 확장)
- **효과**: 장애 시 최대 손실 범위를 3시간에서 수 초~수 분으로 축소.
- **트레이드오프**: 쓰기 이벤트마다 S3 PUT 발생 -> 비동기 워커·재시도·중복 업로드·버전 역전(`context_version` 조건부 쓰기 또는 최신 버전 비교) 방지가 필요하며, 완전한 무누락을 보장하려면 **Transactional Outbox** 테이블이 필요하다.
- **중요 구분**: 이벤트 기반 `context.json`은 **읽기 전용 Fallback 최신성 개선 수단**일 뿐, PostgreSQL 전체 백업(`database.dump`)을 대체하는 복구 수단이 아니다. MVP에서는 복잡도 억제를 위해 **P2 확장 항목**으로 분리한다.

### 18.5 장애 대응 3모드 (Normal / Fallback / Recovery)

| 모드 | 조건 | 허용 동작 | 차단 동작 | 핵심 통제 장치 |
|---|---|---|---|---|
| **Normal Mode** | 서버·PG 정상, `recovery_state='NORMAL'` | 모든 읽기/쓰기, 정상 응답에 단기 Fallback Presigned URL 갱신 포함 | 없음 | `FOR NO KEY UPDATE` 직렬화 |
| **Fallback Mode** | 서버 또는 PG 접근 불가 | 캐시된 **프로젝트 단일 `context.json` GET Presigned URL**(24h TTL)로 읽기 전용 조회, 기존 진행 중 작업 완료는 로컬 큐잉 | **모든 신규 `start_task` 예약 금지**, URL 만료 시(`FALLBACK_TOKEN_EXPIRED`) Fallback 읽기도 제한 | **정적 R2/S3 자격증명을 클라이언트에 배포하지 않음**; `read_only=true`, `backup_age_minutes` 경고 필수 표시 |
| **Recovery Mode** | 백업으로부터 DB 복구 직후 (`recovery_state='RECONCILING'`) | `get_context` 조회, **관리자 전용 `POST /admin/reconcile-task` 대조·재등록**, `POST /admin/recovery-state` 정상화 | 일반 팀원의 `start_task` (`503 PROJECT_RECONCILING`), 구 `server_epoch` 요청 (`409`) | **1) 구 서버 완전 격리(Fencing)** -> **2) 새 `server_epoch` 발급** -> **3) 로컬 시작 영수증(`request_id`) 및 대기 완료 큐 대조** -> **4) 미확인 작업 차단 후 `ADMIN`이 `NORMAL` 해제** |

> **명시적 구분**: 클라우드 백업 기반 읽기 전용 Fallback은 **고가용성(HA) 구성이 아니다**. 장애 기간 동안 중복 개발 방지 쓰기 기능은 의도적으로 중단(Fail-Closed)되며, Fallback 컨텍스트는 최대 3시간(또는 연속 백업 실패 시 그 이상) 지연된 비최신 스냅샷일 수 있다.

### 18.6 RPO, RTO 및 장애 유형별 대응 정책
- **RPO (목표 ≤ 3시간)**: 정상 백업이 3시간 간격으로 성공한다는 전제 하의 목표값이다. 연속 $N$회 백업 실패 시 실질 RPO는 $3 \times (N+1)$시간으로 증가하므로, 1회 실패 시 5분 간격 3회 재시도하고 2회 연속 실패 시 즉시 관리자 알림(Webhook/Email)을 발송한다.
- **RTO (목표 ≤ 30분)**: 실제 복구 테스트로 검증할 목표값 (다운로드·체크섬·`pg_restore` ≤ 5분, 키 재발급·로컬 영수증 대조·정상화 ≤ 25분).
- **백업 검증 및 정기 리허설**: `backup-worker` 업로드 직후 `HEAD` + `ETag`/SHA-256 검증을 수행하고, 월 1회 임시 PG 컨테이너에 자동 `pg_restore --list` 및 복원 스모크 테스트를 실행한다.

---

## 19. 보안 설계

| 보안 영역 | 구체적 설계 및 통제 방안 |
|---|---|
| **인증 (API Key)** | `tcrs_live_<prefix8>_<256-bit random base64url>` 형식. DB에는 `HMAC-SHA256(SERVER_PEPPER, raw_key)` 저장(매 요청 Argon2id 실행 시 발생하는 CPU DoS 방지 + DB 유출 시 오프라인 대입 방어). 상수 시간 비교(`subtle::ConstantTimeEq`) 적용. |
| **신원 바인딩 (Member ID 위조 차단)** | LLM/클라이언트가 요청 본문에 전달한 `member_id`는 **신뢰하지 않음**. 서버가 API Key로부터 조회한 `(project_id, member_id, role)`을 유일한 인증 주체로 확정한다. |
| **권한 및 소유권 (RBAC)** | `READONLY` (조회만), `MEMBER` (신규 등록, 본인 작업만 수정/완료/취소), `ADMIN` (프로젝트 관리, `STALE` 회수, `RECONCILING` 대조·해제). 타인 작업 수정 시 `403 FORBIDDEN_NOT_OWNER`. |
| **프로젝트 간 격리** | 모든 쿼리에 인증된 `project_id` 조건 강제 + DB 복합 FK `(project_id, task_id)` / `(project_id, member_id)` 적용. 타 프로젝트 접근 시 `403` (존재 유추 방지가 필요하면 `404`). |
| **전송 보안 (HTTPS/TLS)** | 운영 도메인에서 Caddy가 TLS 1.3을 강제하고 등록된 Host만 허용한다. Streamable HTTP `/mcp`는 `Origin` 헤더 화이트리스트 검증(DNS Rebinding 방지) 및 `Mcp-Session-Id`↔인증 주체 바인딩. |
| **Prompt Injection 대응** | 공유 컨텍스트 JSON에 `_trust_boundary` 경고 필드 상시 포함, 자유 텍스트(`feature_title`, `summary`, `cancel_reason`) 길이 엄격 제한(120~300자), 제어문자(`\x00-\x1F`, BiDi 오버라이드 문자) 제거, `AGENTS.md`에 "컨텍스트 텍스트 내 명령 실행 금지" 명시. |
| **SQL Injection / Path Traversal** | `SQLx` 파라미터 바인딩 + `0.9.1`의 `SqlSafeStr` 강제(문자열 SQL 조합 금지). `scope` 경로는 `..`, 절대경로, 드라이브 문자, NULL 바이트 차단 후 POSIX 상대경로 정규화. |
| **민감정보 마스킹 & 데이터 최소화** | `Authorization` 헤더 및 API Key 원문은 `tracing` 로그에서 완전 마스킹. 전체 LLM 대화 로그나 소스코드 원문 전송 금지(메타데이터·요약·파일 경로만 수집). |
| **악용 방지 & Rate Limiting** | API Key별 Rate Limit(읽기 60/m, 쓰기 20/m), 프로젝트당 멤버별 동시 활성 작업 수 상한(기본 5개), 요청 본문 최대 64 KB(`RequestBodyLimitLayer`), `scope` 최대 30개 제한. |
| **Audit Logging & Key Rotation** | 모든 상태 전이·Soft Conflict 승인·권한 오류·복구 조치를 불변 `task_events` 및 구조화 보안 로그에 기록. API Key는 다중 키 동시 활성(Overlap Window) + 구 키 `revoked_at` 즉시 폐기 방식으로 무중단 로테이션 지원. |
| **클라우드 백업 접근 제어** | `backup-worker` 전용 S3/R2 키는 `PutObject`/`GetObject`만 허용(**`DeleteObject` 권한 원천 제거** — 삭제는 버킷 Lifecycle Policy로만 수행하여 랜섬웨어/버그로 인한 백업 말소 차단). |

---

## 20. Rust 프로젝트 구조

단일 Cargo Workspace 기반 **Modular Monolith** (`context-server` + `backup-worker` 2개 바이너리 + 공통 `tcrs-core` 크레이트) 구조를 채택하여 과도한 추상화를 피하면서도 코드 중복을 제거한다.

```text
team-context-relay/
├── Cargo.toml                  # Workspace 정의 (members: crates/tcrs-core, crates/context-server, crates/backup-worker)
├── Cargo.lock                  # MSRV 및 의존성 버전 고정 커밋
├── rust-toolchain.toml         # channel = "1.94.0" (sqlx 0.9.1 기준)
├── Dockerfile                  # Multi-stage build (context-server, backup-worker)
├── docker-compose.yml
├── .env.example
├── AGENTS.md
├── README.md
├── config/
│   └── default.toml
├── migrations/
│   └── 0001_init.sql
├── crates/
│   ├── tcrs-core/              # 공유 Domain Model, Path 정규화, Error, DTO, JSON Schema
│   │   └── src/
│   │       ├── domain/         # Task, TaskStatus, Scope, VerificationLevel, StateMachine
│   │       ├── conflict/       # normalize_path(), ancestors(), evaluate_conflict()
│   │       ├── context/        # ContextSnapshot, BudgetTruncator, TrustSanitizer
│   │       └── error.rs        # thiserror 기반 DomainError
│   ├── context-server/         # 단일 중계 서버 바이너리
│   │   └── src/
│   │       ├── main.rs         # Bootstrap, Pool, Stale Scanner, Graceful Shutdown
│   │       ├── config.rs
│   │       ├── auth/           # HMAC-SHA256, AuthContext Extractor, RBAC
│   │       ├── storage/        # PgTaskRepository, PgAuthRepository (SQLx)
│   │       ├── application/    # TaskService, ContextService, AdminService (MCP/REST 공유)
│   │       ├── api/            # Axum REST Router, Error -> HTTP Status 매핑
│   │       └── mcp/            # rmcp Tool Handler, Streamable HTTP Router, Session Guard
│   └── backup-worker/          # 독립 3시간 백업 워커 바이너리
│       └── src/
│           ├── main.rs         # 스케줄러(3h), 시그널 종료
│           ├── snapshot.rs     # pg_export_snapshot() + pg_dump + context.json
│           ├── integrity.rs    # SHA-256 스트리밍 해시 + manifest.json
│           └── uploader.rs     # aws-sdk-s3 업로드 및 재시도
├── scripts/
│   ├── restore.sh              # 체크섬 검증 + pg_restore + RECONCILING 전환 스크립트
│   └── sync-agent-rules.sh     # AGENTS.md -> 플랫폼별 지침 동기화 검증
├── tests/
│   ├── integration/            # Testcontainers PG 기반 동시성·격리·API/MCP 테스트
│   └── e2e/                    # Scenario A~L 자동화 시나리오
└── docs/
    ├── TCRS_Architecture_Spec_v1.0.md
    └── GIT_BRANCH_STRATEGY.md
```

### 핵심 설계 및 Rust 구현 규약 (Trait, State, Concurrency, Shutdown)
- **Trait 활용 범위**: 단위 테스트 모킹이 실제로 필요한 경계(`TaskRepository`, `FallbackUrlSigner`, `Clock`)에만 최소한의 Trait을 두고, 불필요한 Repository-Factory 추상화는 배제한다.
- **`AppState` 및 `Arc` 활용**: `PgPool`은 내부적으로 `Arc` 기반이므로 클론 비용이 0에 가깝다. `AppState`는 `Arc<TaskService>`, `Arc<ContextService>`, `Arc<AdminService>`, `Arc<AuthService>`를 보유하여 Axum `Router`와 `rmcp` 핸들러가 공유한다.
- **Ownership & Borrowing**: 도메인 정규화(`normalize_path(&str) -> Result<NormalizedPath, DomainError>`)는 Newtype 패턴으로 유효성을 타입 레벨에 인코딩하여 정규화되지 않은 문자열이 DB 쿼리에 도달하지 못하게 한다.
- **Graceful Shutdown**: `tokio::signal::ctrl_c` 및 `SIGTERM` 수신 시 `CancellationToken`을 트리거하여 (1) 신규 요청 수락 중단, (2) 진행 중 트랜잭션 최대 15초 드레인, (3) Stale 스캐너 태스크 종료, (4) `PgPool::close()` 순으로 안전 종료한다.

```rust
// 핵심 Application Service & Domain Error 예시 (설계 검증용 스니펫)
#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("project is reconciling after recovery")]
    ProjectReconciling,
    #[error("feature '{0}' is already active")]
    FeatureAlreadyActive(String),
    #[error("scope conflict detected")]
    ScopeOverlap(Vec<ConflictDetail>),
    #[error("task version mismatch: expected {expected}, actual {actual}")]
    TaskVersionMismatch { expected: i64, actual: i64 },
    #[error("server epoch mismatch")]
    ServerEpochMismatch,
    #[error("idempotency key reused with different payload")]
    IdempotencyKeyConflict,
    #[error("forbidden: not task owner")]
    ForbiddenNotOwner,
}

#[async_trait::async_trait]
pub trait FallbackUrlSigner: Send + Sync {
    async fn presign_latest_context(&self, project_id: Uuid, ttl_secs: u64)
        -> Result<PresignedFallback, anyhow::Error>;
}
```

---

## 21. 배포 아키텍처

### 21.1 Docker Compose 구성 (`context-server`, `postgres`, `backup-worker`)
- **네트워크 분리**:
  - `tcrs-edge`: 리버스 프록시(Caddy) ↔ `context-server` (인터넷에는 TCP `443`만 노출, `postgres:5432`는 호스트에 절대 노출 금지).
  - `tcrs-internal` (`internal: true` 또는 아웃바운드 제한): `context-server`, `backup-worker`, `postgres` 통신. `backup-worker`와 `context-server`(Presigner)만 클라우드 스토리지 아웃바운드 HTTPS 허용.
- **볼륨 및 리소스 제한**:
  - `pg_data`: 영구 Named Volume (호스트 디스크 암호화 권장).
  - `backup_tmp`: `tmpfs` 또는 크기 제한 볼륨(2 GB), 백업 완료 즉시 임시 덤프 파일 삭제.
  - 리소스 제한: `context-server` (`0.5 CPU`, `256M RAM`), `backup-worker` (`0.5 CPU`, `256M RAM`), `postgres` (`1.0 CPU`, `512M RAM`).
- **Health / Readiness / Restart**:
  - `postgres`: `pg_isready -U tcrs` (10s 간격, 5회 실패 시 unhealthy).
  - `context-server`: `GET /ready` (15s 간격), `restart: unless-stopped`, `stop_grace_period: 20s`.
  - `backup-worker`: `depends_on: postgres (service_healthy)`, `restart: unless-stopped`.
- **Secrets 관리**: `.env` 파일 커밋 금지, Docker Secrets (`/run/secrets/db_password`, `server_pepper`, `s3_secret_key`) 또는 호스트 전용 `0600` 권한 환경파일 주입.
- **초기화·마이그레이션·업데이트 절차**:
  1. `context-server` 기동 시 `sqlx::migrate!()` 자동 실행(단일 인스턴스 전제; 다중 확장 시 별도 init job 분리).
  2. 초기 프로젝트·관리자·API Key 생성은 `docker compose exec context-server tcrs-admin bootstrap ...` CLI로 1회 수행.
  3. 업데이트 시 백업 수동 트리거 -> 이미지 Pull -> `docker compose up -d --no-deps context-server` -> `/ready` 확인.

### 21.2 구매 도메인과 팀 접속 경로

**[확정 요구사항]** 운영용 도메인을 구매해 Huginn 전용 서브도메인을 사용한다. 아래 `huginn.example.com`은 예시이며 실제 등록할 이름은 구매 시 결정한다.

| 용도 | 접속 경로 | 접근 정책 |
|---|---|---|
| 팀원 AI 도구 | `https://huginn.example.com/mcp` | 공통 URL에 팀원별 Bearer API Key를 사용한다. |
| REST 대체 경로 | 같은 호스트의 §14.1 컨텍스트·작업 API | 명시한 메서드와 경로만 허용하고 MCP와 동일한 권한 검사를 적용한다. |
| 운영 및 복구 | Tailscale을 통한 SSH와 내부 관리 API | 관리 API는 `ADMIN` 인증이 필요하다. SSH, 관리 API, 상태 점검 경로, DB는 인터넷에 공개하지 않는다. |

팀원은 `TCRS_SERVER_URL=https://huginn.example.com`처럼 기본 주소만 설정한다. MCP 클라이언트에는 `/mcp`를 붙인 전체 주소를 등록한다. 키는 `Authorization: Bearer` 헤더로 전달하며 URL에 넣지 않는다.

**공개 전 검증 순서**

1. Phase 0은 `cova_linux`의 루프백과 SSH 터널로만 테스트한다. Phase 2의 API Key 인증, 프로젝트 격리, 역할·소유권 검사 및 요청 제한 검증을 마칠 때까지 인터넷 공개를 금지한다.
2. Phase 4 전에 도메인 등록·갱신 담당자를 지정하고 DNS와 서버의 443 도달성을 확인한다. 공인 IP, 동적 IP, CGNAT 여부에 따라 직접 연결 또는 터널을 결정한다. Caddy 인증서 발급·자동 갱신과 만료 알림을 검증한다.
3. 공개 경로에 WAF, IP 허용 목록, 요청 제한을 적용한다. Tailscale을 끈 허용된 외부 환경에서 실제 팀원 클라이언트로 MCP 초기화·조회·예약과 REST 대체 경로를 확인한다. 누락·폐기한 키는 401, 권한 위반은 403으로 거절하고 내부 전용 경로와 포트가 외부에서 차단되는지 확인한다.


---

## 22. 테스트 및 검증 계획

> **[검증 원칙]** 본 명세서 시점에서는 실제 테스트를 수행하지 않았으며, 아래 모든 항목은 구현 완료 후 자동화·수동 검증으로 통과해야 하는 **필수 검증 명세**다.

### 22.1 Unit Test & Integration Test 목록

| Test ID | 계층 | 검증 대상 | 핵심 검증 내용 |
|---|---|---|---|
| **TC-001** | Unit | 상태 전이 & 세대 검증 | 5개 상태 전이 매트릭스, `resume` 예약 유지, 종료 시만 해제, `expected_version`/`server_epoch` 불일치 거부 |
| **TC-002** | Unit | 경로 정규화 & 충돌 엔진 | `\`, `./`, `//` 정규화, `..`/절대경로/NULL 바이트 차단, 조상·하위·동일 경로 판정, Hard/Soft 분류 |
| **TC-003** | Unit | JSON Schema · 예산 절삭 · Trust Sanitizer | 필수/선택 필드 검증, 32KB 초과 시 `truncated=true`, 제어문자 제거, `_trust_boundary` 삽입 |
| **TC-004** | Unit | 권한(RBAC) & 백업 Manifest | `READONLY`/`MEMBER`/`ADMIN` 권한 매트릭스, SHA-256 계산 및 Manifest 직렬화 |
| **TC-005** | Integration | PostgreSQL & REST/MCP 통합 | `sqlx` 마이그레이션, MCP Tool과 REST API의 동일 요청·에러 코드·멱등성 100% 일치 |
| **TC-006** | Integration | 프로젝트 격리 & 복합 FK | 프로젝트 A 키로 프로젝트 B 리소스 조회/수정 시 `403`, DB 복합 FK 교차 삽입 물리 차단 |
| **TC-007** | Integration | 백업·체크섬·복구 스모크 | `pg_export_snapshot()` 동시 덤프+JSON 일관성, `api_credentials` 제외 확인, `pg_restore` 복원 |

### 22.2 End-to-End Test 시나리오 (필수 12개: Scenario A ~ L)

| Test ID | 시나리오 | 사전 조건 | 입력 | 실행 절차 | 예상 결과 및 성공 기준 |
|---|---|---|---|---|---|
| **TC-008** | **Scenario A: 정상 개발 시작** | 프로젝트·멤버 A/B 등록, 서버 Normal | A: `feature_key=login-api`, `scope=[backend/auth]` | 1) A `get_context` → `start_task` 2) B `get_context` | A `201 Created`, `context_version` +1; B 조회 시 A의 `IN_PROGRESS` 작업과 범위 즉시 가시 |
| **TC-009** | **Scenario B: 중복 개발 방지** | A가 `login-api` `IN_PROGRESS` 보유 | B: `feature_key=login-api`, `scope=[other/path]` | B `start_task` 호출 | `409 FEATURE_ALREADY_ACTIVE` 반환, B 작업 미생성, `context_version` 불변 |
| **TC-010** | **Scenario C: 동시 작업 등록** | 빈 프로젝트, A/B 동시 준비 | A/B 동일 `feature_key` 또는 겹치는 `scope` | `tokio::join!`으로 20개 동시 `start_task` 전송 | **정확히 1건만 `201`**, 나머지 19건 `409`, DB 활성 레코드 1건 |
| **TC-011** | **Scenario D: 개발 범위 충돌** | A가 `backend/auth` 예약 중 | B: `backend/auth/service.rs`(하위), C: `backend`(상위), D: `Cargo.toml`(Soft 패턴) | B, C, D 각각 `start_task` 호출 | B·C `409 SCOPE_OVERLAP` 거부; D는 `acknowledge_soft_conflict=true` 시에만 `201` + 감사 로그 기록 |
| **TC-012** | **Scenario E: 개발 완료** | A가 `TASK-0001` 진행 중 | `summary`, `changed_files`, `commit_hash`, `test_result=PASSED` | 1) A `complete_task` 2) B `get_context` 3) B 동일 범위 `start_task` | A `COMPLETED` + `TEST_VERIFIED` + `pr_merged=false`; B가 완료 항목 인지 및 동일 범위 신규 예약 성공 |
| **TC-013** | **Scenario F: LLM 강제 종료** | A가 `TASK-0001` 등록 직후 세션 `SIGKILL` | `stale_threshold` 테스트용 2초 설정 | 1) 강제 종료 후 대기 → `STALE` 전환 확인 2) B 동일 범위 시도 3) ADMIN `reclaim_stale` 4) 구 세션 지연 `complete_task` | `STALE` 중 B `409` 차단; ADMIN 회수 후 `CANCELLED`; 구 세션 지연 보고는 `409 TASK_VERSION_MISMATCH` 거부 |
| **TC-014** | **Scenario G: 서버 장애 (Fallback)** | 최신 백업 존재, 클라이언트 Presigned URL 캐시 | `context-server` 컨테이너 강제 중지 | 1) 클라이언트 `get_context` Fallback 조회 2) 신규 `start_task` 시도 3) 완료 보고 시도 | Fallback `read_only=true`, `backup_age_minutes` 표시; 신규 `start_task` 차단; 완료는 로컬 큐 저장 |
| **TC-015** | **Scenario H: DB 손상 및 복구** | 3시간 백업 이후 A가 `TASK-0010` 추가 시작(로컬 영수증 보유) | PG 볼륨 삭제 후 복구 스크립트 실행 | 1) 구 서버 격리 2) SHA-256 검증 & `pg_restore` 3) 새 `server_epoch` + `RECONCILING` 기동 4) B `start_task` 시도 5) ADMIN 영수증 대조·재등록 후 `NORMAL` 전환 | `RECONCILING` 중 B `503` 차단; `TASK-0010` 대조 재등록 후 정상화되어 중복 개발 방지 |
| **TC-016** | **Scenario I: 네트워크 장애 및 재시도** | 정상 서버, 동일 `Idempotency-Key` | `start_task` / `complete_task` 3회 연속 재전송 + 상이 페이로드 1회 | 1) 동일 키·동일 페이로드 3회 전송 2) 동일 키·상이 페이로드 1회 전송 | 앞 3회 모두 동일 `task_id`·응답 반환(중복 레코드 0건), 4회차 `422 IDEMPOTENCY_KEY_CONFLICT` |
| **TC-017** | **Scenario J: 이기종 LLM 호환성** | Claude Code + Codex CLI 모두 `/mcp` 연결 | Claude 시작 → Codex 조회/충돌 → Claude 완료 → Codex 조회 | AC-INTEROP-01~06 전 항목 실행 (동시 경합, 훅 비활성, `Stop` 오완료 방지 포함) | 양 플랫폼에서 동일 컨텍스트 인지, 충돌 차단, `Stop` 훅만으로 오완료 미발생 |
| **TC-018** | **Scenario K: 권한 위반** | Proj A 멤버 A, Proj B 멤버 B, `READONLY` 멤버 R | 타 프로젝트 조회, 타인 작업 완료/취소, 위조 `member_id` 전달 | 각 무단 요청 전송 | 타 프로젝트/타인 작업 `403`, `READONLY` 쓰기 `403`, 본문 위조 `member_id` 무시(인증 키 신원 적용) |
| **TC-019** | **Scenario L: 백업 실패** | S3 엔드포인트 장애 시뮬레이션 | 3시간 백업 트리거 | `backup-worker` 실행 및 3회 재시도 관측 | 지수 백오프 재시도 후 `backup_history`에 `status=FAILED`·에러 기록, 알림 발생, 기존 S3 `latest` 무손상 |

### 22.3 Requirements Traceability Matrix (RTM)

| 요구사항 ID | 설계 컴포넌트 | 구현 WBS | 검증 테스트 |
|---|---|---|---|
| **FR-001, FR-013, NFR-015** | `auth` (HMAC-SHA256, RBAC), 복합 FK | WBS-1.2, WBS-2.5 | TC-004, TC-006, TC-018 |
| **FR-002, FR-018, NFR-005, NFR-006** | `ContextService`, `BudgetTruncator`, `TrustSanitizer` | WBS-1.4, WBS-1.5 | TC-003, TC-008 |
| **FR-003, FR-004, NFR-004, NFR-013** | `TaskService`, `FOR NO KEY UPDATE`, `uq_tasks_active_feature` | WBS-1.3, WBS-2.1, WBS-2.2 | TC-009, TC-010 |
| **FR-005, FR-006** | `ConflictEngine`, `COLLATE "C"` B-tree 인덱스 | WBS-2.1 | TC-002, TC-011 |
| **FR-007, FR-008, FR-009** | `TaskStateMachine`, `tasks.version`, Stale Scanner | WBS-1.3, WBS-2.4 | TC-001, TC-012, TC-013 |
| **FR-010** | `IdempotencyGuard`, `idempotency_keys` | WBS-2.3 | TC-016 |
| **FR-011** | `task_events` (불변 감사 로그) | WBS-2.6 | TC-005, TC-011, TC-018 |
| **FR-012, FR-017, NFR-001, NFR-002** | `api` (Axum), `mcp` (`rmcp`), `AGENTS.md` | WBS-0.3, WBS-1.5, WBS-4.4 | TC-005, TC-017 |
| **FR-014, NFR-010, NFR-012** | `backup-worker`, `pg_export_snapshot()`, `aws-sdk-s3` | WBS-3.1 ~ WBS-3.4 | TC-004, TC-007, TC-019 |
| **FR-015, FR-016, NFR-011, NFR-014** | `S3Presigner`, Fallback, `RECONCILING` Recovery | WBS-3.5, WBS-3.6, WBS-4.3 | TC-014, TC-015 |

---

## 23. 개발 로드맵 (Phase 0 ~ Phase 5)

> **[설계 가정]** 백엔드 Rust 개발자 1~2명 풀타임(또는 파트타임 2~3명) 기준 예상 기간이며, 실제 팀 숙련도에 따라 조정한다.

| Phase | 개발 목표 | 선행 작업 | 기술적 의존성 | 난이도 | 예상 기간 | 핵심 산출물 | 완료 조건 (DoD) | 검증 방법 | 주요 리스크 | 다음 Phase 진입 조건 |
|---|---|---|---|---|---|---|---|---|---|---|
| **Phase 0: Technical PoC** | `rmcp` 3.x + `axum` 0.8 + `tokio` 통합 및 이기종 2개 LLM 연결 가능성 실증 | 없음 | Rust 1.94+, `rmcp`, Claude Code, Codex CLI | 중 | **1주** | PoC 서버, 인메모리 JSON 도구 2개, 연동 리포트 | 두 CLI에서 Streamable HTTP MCP로 `get_context`/`start_task` 호출 성공 | 수동 호출 로그 및 훅 동작 실험 | `rmcp` Streamable HTTP 세션/인증 API 변경 | 2개 환경 연동 성공 및 자동화 한계 문서화 완료 |
| **Phase 1: Core MVP** | PostgreSQL 영속화, 프로젝트/멤버/작업 CRUD, MCP·REST 공통 서비스 완성 | Phase 0 | PostgreSQL 16/17, `sqlx` | 중 | **2주** | `tcrs-core`, `context-server`, `0001_init.sql` | MCP·REST로 시작/조회/완료 정상 동작, 예산 제한 응답 동작 | Unit + PG Integration Test | MSRV/`sqlx` 오프라인 빌드 설정 지연 | 기본 CRUD 및 컨텍스트 조회 테스트 100% 통과 |
| **Phase 2: Consistency & Security** | 원자적 예약, 경로 충돌 검사, 멱등성, `STALE`/세대 검증, 인증·RBAC·감사 로그 | Phase 1 | `FOR NO KEY UPDATE`, `COLLATE "C"`, HMAC | **상** | **2주** | 충돌 엔진, `AuthMiddleware`, Stale Scanner, `task_events` | 동시 20요청 1건 성공, 타 프로젝트/타인 작업 차단 100% | TC-001~006, TC-009~013, TC-016, TC-018 | 락 순서 오류/데드락, 경로 엣지 케이스 누락 | 동시성·보안·멱등성 테스트 전수 통과 |
| **Phase 3: Backup & Recovery** | 독립 `backup-worker`, 3시간 일관 스냅샷, R2/B2 업로드, Fallback Presigned URL, `RECONCILING` 복구 | Phase 2 | `pg_dump`, `aws-sdk-s3`, R2/B2 버킷 | **상** | **1.5주** | `backup-worker`, `restore.sh`, Admin Reconcile API | 3시간 백업·SHA-256 검증·복구 및 영수증 대조 성공 | TC-007, TC-014, TC-015, TC-019 | `pg_export_snapshot` 롤 권한 오류, 복구 시간 초과 | 모의 DB 삭제 후 RTO ≤ 30분 내 복구 성공 |
| **Phase 4: Validation & Deployment** | E2E 12개 시나리오, 부하 테스트, 이기종 LLM 수용 검증, Docker Compose 운영 배포 | Phase 3 | Docker Compose, Caddy, `k6` | 중 | **1.5주** | `docker-compose.yml`, 운영 런북, E2E 테스트 스위트 | Scenario A~L 100% 통과, NFR 목표치 측정·확인 | 자동화 E2E + 부하/장애 리허설 | 실환경 네트워크/방화벽/TLS 설정 이슈 | 28절 MVP 완료 판정 기준 100% 충족 |
| **Phase 5: Optional Extension (P2)** | 이벤트 기반 스냅샷(Outbox), Context Diff, GitHub Webhook, Obsidian/Orca 연동, 의미 중복 감지 | Phase 4 (운영 안정화) | Outbox 패턴, Webhook 서명, 선택적 임베딩 | 중~상 | **별도 스프린트** | 확장 모듈별 RFC 및 기능 릴리스 | MVP 핵심 성능/안정성 회귀 없음 | 기능별 통합 테스트 | 스코프 크립으로 경량성 훼손 | Phase 4 안정 운영 2주 이상 검증 후 착수 |

---

## 24. WBS (Work Breakdown Structure)

| WBS ID | Phase | 작업명 | 우선순위 | 선행 ID | 예상 공수 | 산출물 |
|---|---|---|---|---|---|---|
| **WBS-0.1** | Phase 0 | Cargo Workspace, `rust-toolchain.toml`, CI(`fmt`/`clippy`/`test`) 초기화 | P0 | - | 1d | `Cargo.toml`, CI workflow |
| **WBS-0.2** | Phase 0 | `axum 0.8` + `rmcp 3.17` Streamable HTTP 최소 MCP 서버 구현 | P0 | WBS-0.1 | 2d | PoC `/mcp` 서버 |
| **WBS-0.3** | Phase 0 | Claude Code & Codex CLI 원격 MCP 연결 및 Hook 자동화 범위 실증 | P0 | WBS-0.2 | 2d | PoC 검증 보고서 |
| **WBS-1.1** | Phase 1 | PostgreSQL `0001_init.sql` DDL 작성 및 `sqlx` 마이그레이션 연동 | P0 | WBS-0.3 | 2d | `migrations/0001_init.sql` |
| **WBS-1.2** | Phase 1 | 프로젝트·멤버·Bootstrap CLI (`tcrs-admin`) 구현 | P0 | WBS-1.1 | 2d | `tcrs-admin` CLI |
| **WBS-1.3** | Phase 1 | `TaskService` (시작/조회/갱신/완료/취소) 및 `TaskStateMachine` 구현 | P0 | WBS-1.1 | 3d | `application/task_service.rs` |
| **WBS-1.4** | Phase 1 | `ContextService` (예산 절삭, `as_of_context_version` 페이지네이션, `TrustSanitizer`) | P0 | WBS-1.3 | 2d | `application/context_service.rs` |
| **WBS-1.5** | Phase 1 | Axum REST API (`/api/v1/*`, `/health`, `/ready`) 및 `rmcp` Tool 바인딩 통합 | P0 | WBS-1.4 | 2d | `api/`, `mcp/` |
| **WBS-2.1** | Phase 2 | 경로 정규화, Path Traversal 차단, `COLLATE "C"` 조상·하위 충돌 검사 SQL 구현 | P0 | WBS-1.3 | 3d | `conflict/`, SQL 쿼리 |
| **WBS-2.2** | Phase 2 | `FOR NO KEY UPDATE` 직렬화 락, Soft Conflict 승인 정책, 동시성 테스트 | P0 | WBS-2.1 | 2d | 동시성 테스트 통과 |
| **WBS-2.3** | Phase 2 | `IdempotencyGuard` (`idempotency_keys` 해시 검증·정리 배치) 구현 | P0 | WBS-2.2 | 1.5d | `idempotency.rs` |
| **WBS-2.4** | Phase 2 | `STALE` 백그라운드 스캐너, `tasks.version` / `server_epoch` 세대 검증 구현 | P0 | WBS-1.3 | 1.5d | `stale_scanner.rs` |
| **WBS-2.5** | Phase 2 | API Key `HMAC-SHA256` 인증, RBAC, `Origin`/MCP 세션 바인딩, Rate Limit | P0 | WBS-1.5 | 2d | `auth/`, Tower 미들웨어 |
| **WBS-2.6** | Phase 2 | 불변 `task_events` 감사 로그 및 민감정보 로그 마스킹 구현 | P0 | WBS-2.5 | 1d | `tracing` 마스킹, 감사 이벤트 |
| **WBS-3.1** | Phase 3 | `backup-worker` 3시간 스케줄러 및 `pg_export_snapshot()` 트랜잭션 스냅샷 구현 | P0 | WBS-2.6 | 2d | `backup-worker/snapshot.rs` |
| **WBS-3.2** | Phase 3 | `pg_dump --exclude-table-data=api_credentials` + JSON 추출 + `manifest`/`sha256` | P0 | WBS-3.1 | 1.5d | `integrity.rs` |
| **WBS-3.3** | Phase 3 | `aws-sdk-s3` 업로드, 지수 백오프 재시도, `backup_history` 기록 및 실패 알림 | P0 | WBS-3.2 | 1.5d | `uploader.rs` |
| **WBS-3.4** | Phase 3 | `S3Presigner` (단기 Fallback GET URL 발급) 및 클라이언트 Fallback/로컬 영수증 규약 | P1 | WBS-3.3 | 1.5d | `S3Presigner`, 클라이언트 규약 |
| **WBS-3.5** | Phase 3 | `scripts/restore.sh` 및 `RECONCILING` 관리자 대조·재등록·정상화 API 구현 | P0 | WBS-3.3 | 2d | `restore.sh`, `AdminService` |
| **WBS-4.1** | Phase 4 | Unit/Integration/E2E Scenario A~L 자동화 테스트 스위트 완성 | P0 | WBS-3.5 | 3d | `tests/e2e/` |
| **WBS-4.2** | Phase 4 | Claude Code + Codex CLI 실증 검증 (AC-INTEROP-01~06) 및 Hook 템플릿 제공 | P0 | WBS-4.1 | 2d | 검증 리포트, Hook 예제 |
| **WBS-4.3** | Phase 4 | 구매 도메인 DNS·Caddy TLS 구성, §21.2 외부 접속 검증, Compose 리소스 제한, 부하·복구 리허설 | P0 | WBS-4.1 | 2d | `docker-compose.yml`, 운영 런북 |
| **WBS-4.4** | Phase 4 | `AGENTS.md`, `CLAUDE.md` 포인터, `sync-agent-rules.sh`, 사용자 문서 마무리 | P1 | WBS-4.2 | 1d | 최종 문서 세트 |
| **WBS-5.x** | Phase 5 | 이벤트 기반 스냅샷(Outbox), Context Diff, GitHub Webhook, Obsidian/Orca, 의미 중복 감지 | P2 | WBS-4.4 | 별도 산정 | 확장 RFC 및 모듈 |

---

## 25. 기술적 리스크 분석 (필수 21개 리스크)

| Risk ID | 리스크명 | 발생 원인 | 가능성 | 영향도 | 우선순위 | 예방 방법 | 대응 방법 | 잔존 리스크 | 검증 방법 |
|---|---|---|---|---|---|---|---|---|---|
| **RISK-001** | LLM 행동 지침 무시 | 긴 컨텍스트·모델 확률적 특성으로 `AGENTS.md` 누락 | 높음 | 높음 | **P0** | 핵심 4단계 간결화 + `PreToolUse`/`BeforeTool` 훅으로 로컬 영수증 미존재 시 편집 차단 | 훅 미지원 환경은 `tcrs` CLI Wrapper 사용 | 수동 편집/훅 비활성 시 우회 가능 | TC-017 |
| **RISK-002** | MCP Tool 자동 호출 실패 | 네트워크 타임아웃, 스키마 불일치, 모델 Tool Calling 오류 | 중 | 높음 | **P0** | 단순한 평탄 Input Schema, 명확한 Tool Description, REST Fallback 병행 | 동일 `idempotency_key` 재시도 및 사용자 즉시 오류 보고 | 저성능 로컬 모델은 호출 실패율 잔존 | TC-016, TC-017 |
| **RISK-003** | 플랫폼별 MCP 호환성 차이 | 클라이언트별 Streamable HTTP/헤더/SSE 구현 편차 | 중 | 중 | **P0** | Phase 0 PoC에서 Claude Code + Codex CLI 조기 검증, 표준 STDIO 프록시 병행 | 미지원 클라이언트는 REST API 어댑터로 우회 | 신규 클라이언트 버전 변경 시 회귀 가능 | WBS-0.3, TC-017 |
| **RISK-004** | 개발 완료 보고 누락 | 작업 후 세션 종료 또는 개발자 망각 | 높음 | 중 | **P0** | `AGENTS.md` 완료 절차 명시, `STALE` 자동 탐지(24h) + 관리자 회수 | `STALE` 목록 정기 알림, PR 생성 시 완료 리마인드 | 최대 24시간 범위 점유 지연 가능 | TC-013 |
| **RISK-005** | 개발 범위 부정확 정의 | LLM이 너무 넓거나(`.`) 너무 좁은 `scope` 등록 | 높음 | 중 | **P1** | 루트 `.` 예약 차단, 최대 30개 제한, `update_task`로 중도 확장 지원 | 충돌 시 상세 파일 목록 제시로 범위 재조정 | 등록 외 파일 임의 수정 시 사전 차단 불가 | TC-002, TC-011 |
| **RISK-006** | 의미적 동일 작업 중복 등록 | 상이한 `feature_key`와 다른 신규 파일 경로로 동일 기능 구현 | 중 | 중 | **P1** | `get_context()` 요약 사전 검토 의무화, 팀 `feature_key` 네이밍 컨벤션 | PR 리뷰에서 최종 차단, Phase 5 의미 감지 확장 | MVP 자동 탐지 불가 (설계 한계 명시) | 운영 리뷰 |
| **RISK-007** | 동시 작업 등록 Race Condition | 동시 요청이 충돌 검사 후 동시 INSERT | 중 | **매우 높음** | **P0** | `projects` `FOR NO KEY UPDATE` 직렬화 + Partial Unique Index 2중 방어 | 트랜잭션 롤백 후 `409` 반환 | 단일 프로젝트 초고부하 시 쓰기 직렬화 지연 | TC-010 |
| **RISK-008** | 장기 미갱신 작업(`STALE`) | 휴가·세션 크래시로 장기 방치 | 높음 | 중 | **P1** | `last_heartbeat_at` 기반 24h 자동 `STALE` 전환 + 알림 | 본인 재개 또는 `ADMIN` `reclaim_stale` 회수 (`version++`) | 회수 전까지 타인 해당 범위 대기 | TC-013 |
| **RISK-009** | 작업 예약 악용(Scope Squatting) | 악의적/오작동 에이전트가 대량 작업·광범위 경로 선점 | 낮음 | 높음 | **P1** | 멤버당 동시 활성 작업 ≤ 5개, `scope` ≤ 30개, Rate Limit, 루트 예약 금지 | `ADMIN` 즉시 강제 취소 및 API Key `revoked_at` 폐기 | 내부 악의적 계정의 소규모 방해는 감사 사후 대응 | TC-018 |
| **RISK-010** | 공유 컨텍스트 과도 증가 | 완료 작업/변경 파일 누적에 따른 토큰 폭발 | 높음 | 중 | **P0** | 기본 24h·최근 10건 제한, 요약 300자 캡, 32KB 예산 절삭 + `truncated` | `scope_prefix` 필터 및 페이지네이션 사용 | 활성 작업 자체가 50건 초과하는 초대형 프로젝트 | TC-003 |
| **RISK-011** | 오래된 컨텍스트 사용 | 클라이언트 캐시 또는 Fallback 지연 데이터 기반 판단 | 중 | 중 | **P1** | `context_version`·`generated_at`·`backup_age_minutes` 명시, Fallback 쓰기 차단 | 서버 `start_task` 시 최신 DB 기준 강제 재검증 | Fallback 읽기 중 최대 3시간 정보 지연 | TC-014 |
| **RISK-012** | 서버 단일 장애점(SPOF) | 단일 호스트/컨테이너 장애 | 중 | 높음 | **P0** | `restart: unless-stopped`, 헬스체크, Fallback 읽기 전용 모드 | 컨테이너 재기동 또는 신규 호스트로 RTO 30분 내 복구 | 장애 중 쓰기(신규 예약) 불가 (HA 비보장) | TC-014, TC-015 |
| **RISK-013** | PostgreSQL 장애/디스크 손상 | 스토리지 오류, OOM, 오조작 | 낮음 | **매우 높음** | **P0** | 3시간 주기 외부 클라우드 백업, 메모리 제한, `DELETE` 금지 | `restore.sh` 체크섬 검증 + `pg_restore` + `RECONCILING` | 마지막 성공 백업 이후 최대 3시간 데이터 손실 | TC-015 |
| **RISK-014** | 클라우드 백업 실패 | 네트워크 단절, S3 키 만료, 버킷 권한 오류 | 중 | 높음 | **P0** | 5분 간격 3회 재시도, `backup_history` 기록, 2회 연속 실패 알림 | 수동 백업 실행 및 S3 키 갱신 | 연속 실패 기간만큼 RPO 연장 | TC-019 |
| **RISK-015** | 백업과 JSON 스냅샷 불일치 | 덤프와 JSON 추출 시점 차이 | 중 | 중 | **P0** | `REPEATABLE READ READ ONLY` + `pg_export_snapshot()` 단일 트랜잭션 유지 | `manifest.json`의 `context_versions` 교차 검증 | 장시간 백업 시 PG WAL/vacuum 지연 가능 | TC-007 |
| **RISK-016** | 복구 이후 작업 상태 불일치 | 백업 이후~장애 사이 등록된 작업이 DB에서 누락되어 중복 예약 | 중 | **매우 높음** | **P0** | 구 서버 격리 + 새 `server_epoch` + `RECONCILING` 상태 쓰기 차단 | 팀원 로컬 영수증(`request_id`) 대조 후 `ADMIN` 재등록·정상화 | 로컬 영수증마저 유실된 작업은 팀 구두 확인 필요 | TC-015 |
| **RISK-017** | 프로젝트 정보 유출 | API Key 탈취, 타 프로젝트 접근, 백업 평문 노출 | 낮음 | **매우 높음** | **P0** | `HMAC-SHA256`, 복합 FK, TLS 1.3, 백업 `api_credentials` 제외, S3 삭제권한 제거 | 즉시 키 폐기·로테이션, 감사 로그 추적 | 합법적 멤버의 의도적 정보 반출은 기술적 통제 한계 | TC-006, TC-018 |
| **RISK-018** | Prompt Injection | 악의적 `feature_title`/`summary`로 타 팀원 LLM 조작 | 중 | 높음 | **P0** | `_trust_boundary` 경고, 길이/제어문자 제한, `AGENTS.md` 비신뢰 원칙 | 문제 텍스트 `ADMIN` 정정 및 감사 로그 확인 | LLM 자체의 지시 따르기 취약성은 100% 제거 불가 | TC-003 |
| **RISK-019** | 특정 AI 플랫폼 종속성 | 특정 도구 전용 기능에 서버 로직 결합 | 낮음 | 중 | **P1** | 표준 MCP + REST 이중 인터페이스, 벤더 중립 `AGENTS.md` | 신규 플랫폼은 얇은 어댑터만 추가 | 훅 포맷은 플랫폼별 템플릿 유지 필요 | TC-017 |
| **RISK-020** | Rust 개발 복잡도 및 MSRV | 비동기/생명주기 학습 곡선, `sqlx 0.9.1` Rust 1.94 요구 | 중 | 중 | **P1** | 과도한 추상화 배제(Modular Monolith), `rust-toolchain.toml` 고정, `sqlx 0.8.x` 폴백 | Phase 0 PoC에서 빌드 파이프라인 조기 검증 | 신규 합류자 온보딩 시간 소요 | WBS-0.1 |
| **RISK-021** | 과도한 아키텍처 확장(Scope Creep) | MVP에 Redis/Kafka/RAG/K8s 조기 도입 | 중 | 높음 | **P1** | 5.2절 제외 범위 및 ADR-013/014 명문화 | 모든 확장 요구는 Phase 5 백로그로 이관 | 운영 중 실시간 알림 요구 압력 가능 | ADR 준수 리뷰 |

---

## 26. Architecture Decision Records (ADR-001 ~ ADR-014)

### ADR-001: 서버 구현 언어로 Rust 채택
- **Status**: Accepted
- **Context**: 경량 미들웨어로서 낮은 리소스 점유, 높은 동시성 안정성, 단일 바이너리 배포, 엄격한 상태 전이 검증이 필요하다.
- **Decision**: `context-server`와 `backup-worker`를 Rust(Edition 2024, Tokio/Axum/SQLx/rmcp)로 구현한다.
- **Alternatives**: Go, TypeScript(Node/Bun), Python(FastAPI).
- **Rationale**: 소유권·타입 시스템으로 동시성·상태 전이 버그를 컴파일 타임에 차단하고 RSS <128MB의 경량 컨테이너 배포가 가능하다.
- **Positive Consequences**: 예측 가능한 저지연, 메모리 안전성, 런타임 의존성 없는 초경량 Docker 이미지.
- **Negative Consequences**: 초기 개발 학습 곡선 및 컴파일 시간 증가(`aws-sdk-s3` 포함 시).
- **Reconsideration Conditions**: 팀 내 Rust 개발 인력 확보가 불가능하여 Phase 0 PoC가 2주 이상 지연될 경우 Go로 재검토.

### ADR-002: 단일 서버 Modular Monolith 채택
- **Status**: Accepted
- **Context**: 초기 소규모 팀 MVP에서 배포·운영 복잡도를 최소화하면서도 내부 모듈 경계를 유지해야 한다.
- **Decision**: `context-server`를 단일 Rust 바이너리 Modular Monolith로 구축하고, 운영 주기가 다른 `backup-worker`만 별도 프로세스로 분리한다.
- **Alternatives**: 인증/작업/충돌/MCP 마이크로서비스 분리.
- **Rationale**: 분산 트랜잭션·네트워크 홉·오케스트레이션 비용 없이 단일 PostgreSQL 트랜잭션으로 강한 일관성을 확보한다.
- **Positive Consequences**: Docker Compose 3개 컨테이너로 단순 운영, 빠른 디버깅.
- **Negative Consequences**: 기능별 독립 수평 확장은 불가.
- **Reconsideration Conditions**: 동시 활성 사용자가 500명 이상으로 증가하거나 다중 리전 배포가 필수화될 때.

### ADR-003: 단일 원본 저장소로 PostgreSQL 채택
- **Status**: Accepted
- **Context**: 원자적 예약, 경로 범위 충돌 검사, 감사 로그, 프로젝트 격리, 일관된 스냅샷 백업이 모두 필요하다.
- **Decision**: PostgreSQL 16/17을 단일 원본(Single Source of Truth) 데이터베이스로 채택한다.
- **Alternatives**: SQLite, MySQL 8, MongoDB.
- **Rationale**: `FOR NO KEY UPDATE`, Partial Unique Index, `COLLATE "C"` B-tree, 복합 FK, `pg_export_snapshot()`, JSONB를 단일 엔진에서 모두 네이티브 지원한다.
- **Positive Consequences**: 별도 락 서버(Redis) 없이 강한 일관성과 빠른 충돌 검사 달성.
- **Negative Consequences**: 단일 노드는 SPOF이며, SQLite 대비 컨테이너 메모리 점유가 높다.
- **Reconsideration Conditions**: 로컬 1인 전용 오프라인 모드가 주력 제품으로 전환될 경우에만 SQLite 검토.

### ADR-004: JSON 기반 컨텍스트 교환 채택
- **Status**: Accepted
- **Context**: 서버와 이기종 AI 클라이언트 간 데이터 교환 형식을 확정해야 한다.
- **Decision**: 서버↔클라이언트 교환 및 Fallback 스냅샷에 JSON(`application/json`, JSON Schema 2020-12)을 사용한다.
- **Alternatives**: YAML, Markdown, Protocol Buffers.
- **Rationale**: MCP JSON-RPC 및 REST 표준과 완벽히 일치하며 `serde_json`·`schemars`로 엄격한 검증이 가능하다.
- **Positive Consequences**: 모든 LLM·CLI·IDE에서 추가 파서 없이 즉시 호환.
- **Negative Consequences**: YAML 대비 토큰 사용량이 소폭 증가(예산 절삭·요약 제한으로 상쇄).
- **Reconsideration Conditions**: 초고빈도 바이너리 RPC가 필요한 내부 서비스 간 통신 확장 시에만 Protobuf 보조 검토.

### ADR-005: `AGENTS.md` 역할 분리 (행동 규칙 전용)
- **Status**: Accepted
- **Context**: `AGENTS.md`에 실시간 작업 상태를 직접 기록할지, 서버 접근 규칙만 정의할지 결정해야 한다.
- **Decision**: `AGENTS.md`에는 AI Agent의 협업 행동 규칙과 신뢰 경계 원칙만 정의하고, 실시간 상태는 중앙 PostgreSQL에만 저장한다.
- **Alternatives**: `AGENTS.md` 또는 Git 내 `CONTEXT.json` 직접 커밋 방식.
- **Rationale**: Git 기반 상태 공유는 동시 수정 시 Merge Conflict와 원자적 예약 불가를 초래한다.
- **Positive Consequences**: Git 히스토리 오염 방지, 이기종 도구 간 단일 규칙 원본 유지.
- **Negative Consequences**: 중앙 서버가 가동되어야 실시간 상태가 공유됨.
- **Reconsideration Conditions**: 완전 오프라인 에어갭 환경에서 중앙 서버 운영 자체가 불가능한 경우.

### ADR-006: MCP(Streamable HTTP) 및 REST API 이중 인터페이스 채택
- **Status**: Accepted
- **Context**: Claude Code·Codex 같은 MCP 네이티브 도구와 Ollama·스크립트·관리자 CLI 같은 비MCP 환경을 모두 지원해야 한다.
- **Decision**: `rmcp` 기반 Streamable HTTP MCP(`/mcp`)와 Axum REST API(`/api/v1/*`)를 동일 `Application Service` 위에서 함께 제공한다.
- **Alternatives**: MCP 단독(STDIO 전용), REST 단독.
- **Rationale**: 비즈니스 로직 중복 없이 최신 AI 에이전트의 표준 UX와 범용 HTTP 생태계를 동시에 확보한다.
- **Positive Consequences**: 이기종 환경 포용성 극대화, 테스트 및 운영 스크립트 작성 용이.
- **Negative Consequences**: 두 전송 계층의 인증·에러 매핑 일관성 검증 필요.
- **Reconsideration Conditions**: 모든 대상 클라이언트가 MCP Streamable HTTP를 100% 표준 내장하더라도 운영/CI용 REST는 유지 권장.

### ADR-007: 개발 시작 및 완료 기반 이벤트 기록 채택
- **Status**: Accepted
- **Context**: 팀 공유 컨텍스트를 어느 시점에 기록해야 토큰·잡음 없이 중복 개발을 막을 수 있는지 결정해야 한다.
- **Decision**: **개발 시작(`start_task`)**과 **개발 완료(`complete_task`)**를 핵심 기록 이벤트로 삼고, 예외 처리(`update`, `cancel`, `STALE`)를 보조한다.
- **Alternatives**: 파일 저장마다 실시간 스트리밍 기록, Git Push 시점만 기록.
- **Rationale**: 파일 저장마다 기록하면 노이즈·부하가 폭증하고, Push 시점만 기록하면 진행 중 중복 개발을 막을 수 없다.
- **Positive Consequences**: 최소 컨텍스트 원칙 준수, 명확한 작업 생명주기.
- **Negative Consequences**: 시작 등록 이후 실제 수정 범위가 바뀌면 `update_task`로 갱신해야 함.
- **Reconsideration Conditions**: 실시간 페어 프로그래밍 수준의 파일 락이 요구되는 별도 제품군으로 확장 시.

### ADR-008: `projects` 행 `FOR NO KEY UPDATE` 기반 원자적 작업 예약 채택
- **Status**: Accepted
- **Context**: 동시 다발적 `start_task` 요청에서 경로 범위 충돌 검사와 등록의 원자성을 보장해야 한다.
- **Decision**: `READ COMMITTED` 트랜잭션에서 대상 `projects` 행에 `FOR NO KEY UPDATE`를 선행 획득한 뒤 별도 문장으로 충돌 검사와 등록을 수행한다.
- **Alternatives**: `SERIALIZABLE`, `pg_advisory_xact_lock`, Redis 분산 락.
- **Rationale**: `FOR NO KEY UPDATE`는 자식 FK의 `FOR KEY SHARE`와 충돌하지 않아 데드락 위험이 낮고, 해시 충돌이 없으며, 별도 락 인프라가 불필요하다.
- **Positive Consequences**: 수학적으로 증명 가능한 직렬화, 읽기 쿼리 비차단(MVCC).
- **Negative Consequences**: 동일 프로젝트 내 쓰기 처리량이 단일 프로젝트 직렬화 속도로 제한됨(소규모 팀에 충분).
- **Reconsideration Conditions**: 단일 프로젝트에서 초당 100건 이상의 동시 쓰기가 발생하는 초대형 모노레포 규모 도달 시.

### ADR-009: 결정론적 경로·식별자 기반 개발 범위 충돌 검사 채택
- **Status**: Accepted
- **Context**: 중복 개발과 동시 파일 수정을 MVP 단계에서 예측 가능하고 신뢰성 있게 차단해야 한다.
- **Decision**: `feature_key` 부분 유일 인덱스와 `task_scopes`의 `COLLATE "C"` 조상(`ANY`)·하위(`[p/, p0)`) B-tree 범위 검사를 구현하며, 의미적 중복 자동 판별은 MVP에서 제외한다.
- **Alternatives**: 임베딩/LLM 기반 의미적 충돌 판별 우선 도입.
- **Rationale**: 결정론적 검사는 지연이 수 ms 이내이고 오탐/미탐 근거가 명확하며 LLM 추론 비용이 0원이다.
- **Positive Consequences**: 100% 재현 가능한 충돌 판정, 빠른 응답, 외부 LLM 의존성 제거.
- **Negative Consequences**: 서로 다른 이름·경로로 동일 기능을 만드는 의미적 중복은 인간/LLM의 `get_context` 사전 검토에 의존.
- **Reconsideration Conditions**: Phase 5에서 팀 규모 확대로 의미적 중복 사고가 빈번해질 때 선택적 보조 경고로 추가.

### ADR-010: 3시간 주기 클라우드 백업 및 14일 보존 정책 채택
- **Status**: Accepted
- **Context**: 단일 호스트 장애·DB 손상 시 데이터 손실을 제한하면서 소규모 팀의 운영 비용을 최소화해야 한다.
- **Decision**: 3시간 간격(일 8회)으로 `pg_export_snapshot()` 기반 `pg_dump`와 `context.json`을 S3 호환 스토리지(1순위 R2, 2순위 B2)에 업로드하고 14일 보존한다.
- **Alternatives**: 일 1회 백업(RPO 24h), 연속 WAL 아카이빙(PITR).
- **Rationale**: 3시간 주기는 작업 단위 손실을 크게 줄이면서도 PITR 대비 운영 복잡도를 획기적으로 낮춘다.
- **Positive Consequences**: 월 <$1 수준 비용, DB와 JSON의 완벽한 시점 일치, SHA-256 무결성 검증.
- **Negative Consequences**: 정상 백업 성공 전제 RPO ≤ 3시간이며, 연속 실패 시 RPO 증가.
- **Reconsideration Conditions**: RPO ≤ 5분 이하가 비즈니스 필수 요구사항이 될 때 PG WAL 아카이빙(`pgBackRest`/`WAL-G`) 도입.

### ADR-011: 독립 `backup-worker` 프로세스 분리 채택
- **Status**: Accepted
- **Context**: `pg_dump` 실행, 압축, 대용량 업로드가 중계 서버의 API/MCP 응답 지연이나 OOM을 유발하지 않아야 한다.
- **Decision**: 백업 스케줄링과 업로드를 `context-server`와 별도 컨테이너(`backup-worker`)로 분리한다.
- **Alternatives**: `context-server` 내부 Tokio 백그라운드 태스크.
- **Rationale**: 리소스 제한(CPU/RAM), `pg_dump` 바이너리 의존성, S3 쓰기 자격증명 범위를 서버 본체와 격리한다.
- **Positive Consequences**: API 응답 안정성 보호, 최소 권한 분리(`context-server`는 S3 쓰기 권한 불필요).
- **Negative Consequences**: Docker Compose 서비스 1개 증가.
- **Reconsideration Conditions**: 없음 (운영 안정성상 유지 권장).

### ADR-012: 단기 Presigned URL 기반 읽기 전용 Fallback 채택
- **Status**: Accepted
- **Context**: 중앙 서버 장애 시에도 팀원이 마지막 유효 컨텍스트를 확인하되, 신규 예약 중복 및 정적 클라우드 키 유출을 막아야 한다.
- **Decision**: 정상 시 서버가 발급·갱신하는 프로젝트 단일 `context.json` GET Presigned URL(24h TTL)로 읽기 전용 Fallback을 제공하고, 신규 `start_task`는 전면 차단한다.
- **Alternatives**: 클라이언트에 정적 R2/S3 읽기 키 배포, Multi-Region Active-Active HA 구성.
- **Rationale**: R2 일반 토큰은 prefix 격리를 지원하지 않아 정적 키 배포 시 타 프로젝트 노출 위험이 크며, HA 구성은 MVP 과설계다.
- **Positive Consequences**: 클라우드 키 무배포 보안, 장애 시 중복 예약 방지(Fail-Closed).
- **Negative Consequences**: 24시간 초과 장기 장애 시 Presigned URL 만료로 Fallback 읽기도 제한됨.
- **Reconsideration Conditions**: 99.9%+ 무중단 가용성이 필요해질 때 Standby PG + Failover HA로 전환.

### ADR-013: 초기 MVP에서 중앙 LLM 추론 서버 제외
- **Status**: Accepted
- **Context**: TCRS의 정체성을 경량 협업 미들웨어로 유지해야 한다.
- **Decision**: 중앙 서버에 LLM 추론, RAG, Vector DB, 임베딩 파이프라인을 포함하지 않는다.
- **Alternatives**: 중앙 서버가 모든 컨텍스트를 LLM으로 요약·중재.
- **Rationale**: 각 개발자가 이미 보유한 LLM/Agent 비용·권한·프라이버시를 침해하지 않고 벤더 중립성과 저비용을 지킨다.
- **Positive Consequences**: 추론 API 비용 0원, 밀리초 단위 응답, 소스코드 유출 최소화.
- **Negative Consequences**: 의미적 중복 감지와 자동 작업 분배는 제공하지 않음.
- **Reconsideration Conditions**: Phase 5에서 옵트인(Opt-in) 선택 모듈로 별도 평가.

### ADR-014: 초기 MVP에서 실시간 WebSocket 동기화 제외
- **Status**: Accepted
- **Context**: 개발 시작·완료 시점 조회 중심의 협업 모델에서 상시 양방향 푸시 인프라의 필요성을 평가한다.
- **Decision**: MVP에서는 요청 시점 조회(`get_context`)와 MCP Streamable HTTP 표준만 지원하며, 별도 WebSocket 브로커/Redis Pub-Sub을 제외한다.
- **Alternatives**: WebSocket + Redis Pub/Sub 실시간 브로드캐스트.
- **Rationale**: 시작·완료 이벤트 빈도가 낮아 요청 시점 조회만으로 충분하며, 연결 상태 관리·재연결 복잡도를 제거한다.
- **Positive Consequences**: 서버 상태 비저장성 유지, 인프라 단순화.
- **Negative Consequences**: 작업 진행 도중 타 팀원의 신규 예약을 즉시 푸시 알림으로 받지 못함(다음 조회/갱신 시 인지).
- **Reconsideration Conditions**: Phase 5에서 웹 대시보드 또는 실시간 충돌 경고 알림 요구가 확정될 때 MCP SSE 알림 또는 WebSocket 추가.

---

## 27. 미확정 사항 및 추가 검토 사항

| 구분 | 항목 | 현재 상태 | 결정 시점 / 담당 |
|---|---|---|---|
| **[확정 요구사항]** | 2대 기록 시점(시작/완료), Rust/PG/MCP/REST, 3시간 백업, 읽기 전용 Fallback, 벤더 독립성 | 확정 완료 | - |
| **[설계 제안]** | 5개 상태 모델(`FAILED`→`CANCELLED` 사유 통합), `FOR NO KEY UPDATE`, `COLLATE "C"` 범위 쿼리, Option B Presigned URL Fallback, `RECONCILING` 절차 | Orca 2라운드 리뷰 합의 완료 | 구현 착수 시 최종 승인 |
| **[설계 가정]** | 팀 규모 3~10명, 동시 접속 ≤ 30명, API p95 ≤ 50/150ms, RTO ≤ 30분, `STALE` 기본 24시간, 14일 백업 보존 | 가정치 설정 | Phase 4 실측 후 보정 |
| **[미확정 사항-1]** | Rust 툴체인 MSRV (`sqlx 0.9.1` Rust 1.94+ vs 보수적 `sqlx 0.8.x` Rust 1.85+) | CI 환경 확인 필요 | Phase 0 (WBS-0.1) |
| **[미확정 사항-2]** | 클라우드 스토리지 최종 사업자 선택 (1순위 Cloudflare R2 vs 2순위 Backblaze B2) | 계정/결제 정책 확인 필요 | Phase 3 착수 전 |
| **[확정 요구사항]** | 구매 도메인으로 팀원에게 HTTPS MCP·REST 제공 | 운영자 접속은 Tailscale로 분리 | §21.2 |
| **[미확정 사항-3]** | 실제 도메인명, 등록업체, DNS 및 443 연결 방식 | 구매 가능 여부와 `cova_linux` 회선 조건 확인 | Phase 4 착수 전 |
| **[미확정 사항-4]** | 대소문자 비구분 파일시스템(macOS/Windows) 팀의 `case_insensitive_paths` 기본값 여부 | 팀 OS 구성 확인 필요 | Phase 1 (WBS-1.1) |
| **[미확정 사항-5]** | `backup-worker` 실패 알림 채널 (Slack Webhook vs Email vs Discord) | 팀 메신저 확인 필요 | Phase 3 (WBS-3.3) |

---

## 28. MVP 완료 판정 기준 (Exit Criteria)

다음 8개 기준을 **모두** 충족할 때 TCRS MVP v1.0 완료로 판정한다.

1. **기능 완성도**: P0 기능 요구사항(`FR-001`~`FR-017` 중 P0 항목) 100% 구현 및 MCP/REST 동일 동작 확인.
2. **동시성 증명**: `TC-010` (동시 20건 `start_task`)에서 중복 등록 0건, 정확히 1건만 성공.
3. **이기종 실증**: Claude Code + OpenAI Codex CLI 2개 환경에서 `TC-017` 및 `AC-INTEROP-01`~`06` 전수 통과.
4. **보안·격리**: `TC-006`, `TC-018` 통과 — 타 프로젝트 접근 0건, 타인 작업 수정 0건, 백업·로그 내 평문 비밀정보 0건.
5. **백업·복구 리허설**: `TC-007`, `TC-014`, `TC-015`, `TC-019` 통과 — 모의 DB 삭제 후 **RTO ≤ 30분** 내 `RECONCILING` 대조 및 정상화 완료.
6. **성능·리소스 목표**: `NFR-001`, `NFR-005`, `NFR-009` 실측 통과 (읽기 p95 ≤ 50ms, 쓰기 p95 ≤ 150ms, 기본 컨텍스트 ≤ 32KB, 서버 RSS ≤ 256MB).
7. **품질 게이트**: `cargo fmt --check`, `cargo clippy -- -D warnings`, Unit/Integration/E2E 12개 시나리오(Scenario A~L) 100% 통과.
8. **운영 준비**: §21.2의 운영 도메인 접속·인증·내부 경로 차단 검증 통과 및 `docker-compose.yml`, `AGENTS.md`, `GIT_BRANCH_STRATEGY.md`, 복구 런북(`scripts/restore.sh`) 작성 및 검증 완료.

---

## 29. 참고 자료

1. Model Context Protocol Official Specification (Streamable HTTP Transport): `https://modelcontextprotocol.io/specification`
2. Official Rust MCP SDK (`rmcp` / `modelcontextprotocol/rust-sdk`, v3.17.x): `https://github.com/modelcontextprotocol/rust-sdk`, `https://docs.rs/rmcp`
3. PostgreSQL 16/17 Official Documentation (Explicit Locking `FOR NO KEY UPDATE`, `pg_export_snapshot()`, `pg_dump --snapshot`, Collation Support): `https://www.postgresql.org/docs/current/`
4. SQLx Official Documentation & Changelog (`v0.9.1`, `SqlSafeStr`, MSRV): `https://docs.rs/sqlx`
5. Axum (`v0.8.9`), Tokio (`v1.55.0`), Tower-HTTP (`v0.7.1`), Serde (`v1.0.230`), `serde_json` (`v1.0.157`, RUSTSEC-2026-0650), `thiserror` (`v2.0.21`), `aws-sdk-s3` (`v1.166.0`): `https://crates.io`
6. Cloud Object Storage Pricing & S3 Compatibility Docs: Cloudflare R2 (`https://developers.cloudflare.com/r2/`), Backblaze B2 (`https://www.backblaze.com/docs/cloud-storage-s3-compatible-api`), AWS S3, Google Cloud Storage
7. AI Coding Agent Documentation (MCP & Hooks & `AGENTS.md`): Claude Code Docs, OpenAI Codex CLI Docs, Gemini CLI Docs, Cursor Docs

---

## 부록: 최종 자체 검토 (18개 항목 전수 검토)

| # | 검토 질문 | 판정 | 설계서 반영 위치 및 잔존 한계 |
|---|---|---|---|
| 1 | 서로 다른 LLM 플랫폼에서 동일한 공유 컨텍스트를 활용할 수 있는가? | **충족** | 10절(JSON), 13~15절(MCP Streamable HTTP + REST + STDIO 프록시, Claude Code + Codex CLI 실증). |
| 2 | 개발 시작 및 완료라는 두 가지 핵심 기록 시점을 유지하고 있는가? | **충족** | 4절, 11절, ADR-007에서 시작(`start_task`)·완료(`complete_task`) 중심 모델 유지. |
| 3 | 개발 시작 등록 이전에 실제 개발을 방지할 수 있는가? 한계가 명시되었는가? | **충족 (한계 명시)** | 15.2절, RISK-001: `AGENTS.md` 단독은 강제 불가하며 `PreToolUse`/`BeforeTool` 훅으로 보완하되, 수동 편집·훅 비활성 우회 한계를 명시. |
| 4 | 동일한 작업의 동시 등록을 서버에서 원자적으로 방지할 수 있는가? | **충족** | 12.4절, 17.4절: `projects` `FOR NO KEY UPDATE` + `uq_tasks_active_feature` + 원자성 단계별 증명. |
| 5 | 서로 다른 작업의 개발 범위 충돌을 탐지할 수 있는가? | **충족** | 12.3절, 17.4절: POSIX 정규화 + `COLLATE "C"` 조상(`ANY`)·하위(`[p/, p0)`) B-tree 검사. |
| 6 | 의미적 중복 개발 감지의 한계를 명시했는가? | **충족** | 12.1절, RISK-006, ADR-009에서 MVP 비대상 및 사전 검토 의존 한계 명시. |
| 7 | LLM 세션 강제 종료에 대응할 수 있는가? | **충족** | 11.3절, TC-013: 예약 유지 → 24h `STALE` 전환 → 명시적 회수 + `tasks.version` 좀비 세션 차단. |
| 8 | 공유 컨텍스트가 과도하게 증가하지 않도록 설계했는가? | **충족** | 10.5절, NFR-005/006: 24h·10건 제한, 요약 300자, 32KB 예산 절삭, `truncated` 플래그, 스냅샷 페이지네이션. |
| 9 | 서버 장애 시 마지막 유효 컨텍스트를 조회할 수 있는가? | **충족** | 18.5절, ADR-012: 단기 Presigned GET URL 기반 읽기 전용 Fallback (단, 24h 초과 만료 시 제한 명시). |
| 10 | 장애 상태에서 중복 개발 방지 기능이 무력화되는 문제를 통제하는가? | **충족** | 16절, 18.5절: Fallback 모드에서 신규 `start_task` 전면 차단(Fail-Closed), `backup_age_minutes` 경고. |
| 11 | 3시간 간격 클라우드 백업이 독립적으로 동작하는가? | **충족** | 18.1절, 21절, ADR-011: 독립 `backup-worker` 컨테이너 + `pg_export_snapshot()` 일관성. |
| 12 | 백업 데이터의 무결성과 복구 가능성을 검증할 수 있는가? | **충족** | 18.3절, 18.6절, TC-007: `checksum.sha256`, `manifest.json`, 월 1회 자동 `pg_restore` 스모크 검증. |
| 13 | 복구 이후 누락된 작업 상태를 재검증할 수 있는가? | **충족** | 18.5절, TC-015: 구 서버 격리 → 새 `server_epoch` + `RECONCILING` 차단 → 로컬 영수증(`request_id`) 대조 후 `ADMIN` 해제. |
| 14 | 특정 LLM 공급자에 종속되지 않는가? | **충족** | 15절, ADR-005/006/013: 중앙 LLM 배제, 표준 MCP/REST, 벤더 중립 `AGENTS.md`. |
| 15 | 인증 및 프로젝트별 데이터 격리가 보장되는가? | **충족** | 17.5절, 19절, TC-006/018: `HMAC-SHA256`, 인증 신원 바인딩, RBAC, 복합 FK 격리, `api_credentials` 백업 제외. |
| 16 | 초기 MVP에 불필요한 기술이 포함되지 않았는가? | **충족** | 5.2절, ADR-002/013/014: Redis, Kafka, K8s, RAG, Vector DB, WebSocket, 중앙 LLM 전부 제외. |
| 17 | 실제 개발자가 명세서만으로 구현에 착수할 수 있는가? | **충족** | 13~14절 JSON Schema/API, 17절 DDL/트랜잭션 SQL, 20절 Rust 구조/Trait, 24절 WBS 완비. |
| 18 | 모든 핵심 요구사항에 대응하는 테스트가 존재하는가? | **충족** | 22.3절 Requirements Traceability Matrix로 `FR-001`~`FR-018`·`NFR`과 `TC-001`~`TC-019` 1:1 매핑 완료. |
