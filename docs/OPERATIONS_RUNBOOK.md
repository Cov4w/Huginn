# Huginn (TCRS) 운영 런북 (Operations Runbook)

## 1. 초기 기동 및 프로젝트 부트스트랩

```sh
(umask 077; set -C; printf 'POSTGRES_PASSWORD=%s\nSERVER_PEPPER=%s\n' "$(openssl rand -hex 32)" "$(openssl rand -hex 32)" > .env)
docker compose up -d --build
curl -fsS http://127.0.0.1:18765/ready
```

첫 프로젝트 및 관리자 키 발급:

```sh
docker compose exec -T context-server tcrs-admin bootstrap project-tcrs-main alice Alice ADMIN
```

---

## 2. API Key 관리 및 무중단 로테이션

- **신규 키 발급** (선택 만료일):
  ```sh
  docker compose exec -T context-server tcrs-admin key issue project-tcrs-main alice laptop-2026 90
  ```
- **무중단 키 로테이션** (새 키 즉시 발급 + 기존 활성 키 24시간 overlap 상한 설정):
  ```sh
  docker compose exec -T context-server tcrs-admin key rotate project-tcrs-main alice laptop-2026-q2 90
  ```
- **키 즉시 폐기** (8자리 `key_prefix` 기준):
  ```sh
  docker compose exec -T context-server tcrs-admin key revoke project-tcrs-main <8char_prefix>
  ```

---

## 3. 클라우드 백업 활성화 및 수동 백업

`.env`에 `S3_ENDPOINT`, `S3_BUCKET`, `S3_REGION`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`를 설정한 뒤 **`context-server`(Fallback Presigned URL 서명용)와 `backup-worker`를 함께 재생성**합니다:

```sh
docker compose --profile backup up -d --build context-server backup-worker
```

수동 1회 백업 실행:

```sh
docker compose --profile backup run --rm backup-worker --once
```

### Google Drive 등 rclone 백엔드 선택 (`--backend rclone`)

S3/R2 대신 Google Drive 등 `rclone` 원격 저장소로 백업할 때는 CLI 플래그 또는 환경변수로 백엔드를 전환합니다. (단, `rclone` 백엔드는 서버의 S3 SigV4 자동 Fallback Presigned URL을 발급하지 않으므로 장애 시 원격 폴더의 `projects/<project_id>/latest/context.json`을 직접 열람합니다.)

1. 호스트에서 `rclone config`로 원격(예: `gdrive`)을 생성하고 설정 파일 권한을 제한합니다(`chmod 600`).
2. `.env`에 `BACKUP_BACKEND=rclone`, `RCLONE_REMOTE=gdrive:Huginn-Backups`, `RCLONE_CONFIG=/config/rclone/rclone.conf`를 설정하고 `rclone.conf`를 컨테이너 `/config/rclone`에 마운트합니다.
3. 수동 1회 검증:
```sh
docker compose --profile backup run --rm backup-worker --once --backend rclone --rclone-remote gdrive:Huginn-Backups
```

---

## 4. 장애 복구 절차 (Disaster Recovery — 목표 RTO ≤ 30분)

1. **구 서버 및 백업 워커 격리 (Fencing)**: 기존 `context-server`와 `backup-worker`를 모두 중지하여 중복 쓰기 및 백업 덮어쓰기를 차단합니다.
   ```sh
   docker compose --profile backup stop context-server backup-worker
   ```
2. **최신 백업 번들 전체 다운로드**: S3/R2에서 최신 `backups/<backup_id>/` 디렉터리 **전체**(`database.dump`, `manifest.json`, `checksum.sha256`, `projects/<project_id>/context.json` 하위 포함)를 로컬 복구 디렉터리로 재귀 다운로드합니다.
3. **체크섬 검증 및 원자적 복원 (`scripts/restore.sh`)**:
   - PostgreSQL은 Compose 내부 네트워크(`internal`)에만 있으므로, `pg_restore`와 `tcrs-admin`이 모두 접근 가능한 내부 복구 환경(예: 내부 네트워크에 연결된 일회성 컨테이너 또는 운영 호스트의 내부 DB 터널)에서 실행합니다.
   ```sh
   CONFIRM_OLD_SERVER_FENCED=yes \
   CONFIRM_TARGET_DB_OVERWRITE=yes \
   DATABASE_URL="postgres://huginn:${POSTGRES_PASSWORD}@postgres:5432/huginn" \
   ./scripts/restore.sh /path/to/backup_dir
   ```
   - `restore.sh`는 64자리 SHA-256 검증 → `pg_restore --single-transaction` → `tcrs-admin recovery begin-all`(새 `server_epoch` 발급 + 전체 프로젝트 `RECONCILING` 전환)을 자동 수행합니다.
4. **API Key 재발급 (`context-server` 중지 상태에서 일회성 `run` 사용)**:
   - 정기 백업에는 `api_credentials`가 제외되므로, 중지된 컨테이너에 `exec`하지 않고 `docker compose run --rm --no-deps --entrypoint tcrs-admin context-server`로 관리자 및 팀원 키를 재발급합니다.
   ```sh
   docker compose run --rm --no-deps --entrypoint tcrs-admin context-server \
     key issue project-tcrs-main alice recovery-admin
   ```
5. **서버 재기동 및 로컬 영수증 대조**:
   - `docker compose start context-server` (`RECONCILING` 상태에서는 일반 `start_task`가 `503 PROJECT_RECONCILING`으로 차단됨).
   - 팀원의 로컬 영수증(`~/.tcrs/receipts/`)에서 백업 이후 시작된 활성 작업을 관리자가 `POST /api/v1/projects/{slug}/admin/reconcile-task`로 재등록합니다.
6. **서비스 정상화 및 백업 워커 재개**:
   ```sh
   docker compose exec -T context-server tcrs-admin recovery complete project-tcrs-main
   docker compose --profile backup start backup-worker
   ```

---

## 5. 외부 공개 및 HTTPS 구성 (§21.2)

### 5.1 Cloudflare Tunnel + WAF 구성 (공인 IP·포트포워딩 불필요, 권장)

1. Cloudflare Zero Trust → **Networks → Tunnels**에서 `cloudflared` 서비스를 호스트에 설치하고 Public Hostname을 연결합니다:
   - Hostname: `huginn.<your-domain>` → Service URL: `http://127.0.0.1:18765` (`HTTP Host Header: localhost`)
2. **Security → Security rules (WAF)**에 필수 규칙 2개를 배포합니다:
   - **Custom rule (Block)**: `(http.host eq "huginn.<your-domain>") and (http.request.uri.path eq "/health" or http.request.uri.path eq "/ready" or http.request.uri.path contains "/admin/")`
   - **Rate limiting rule (Block)**: `(http.host eq "huginn.<your-domain>")`, IP당 10초 30회 초과 시 차단 (미인증 요청 DB 풀 고갈 방어)

### 5.2 GitHub OAuth 2.1 설정 (선택)

1. GitHub **Settings → Developer settings → OAuth Apps → New OAuth App** 생성:
   - Homepage URL: `https://huginn.<your-domain>`
   - Authorization callback URL: `https://huginn.<your-domain>/oauth/github/callback`
2. `.env`에 `HUGINN_PUBLIC_URL`, `HUGINN_OAUTH_DEFAULT_PROJECT`, `GITHUB_CLIENT_ID`, `GITHUB_CLIENT_SECRET`과 접근 게이트(`GITHUB_ALLOWED_REPO=<owner>/<repo>` 또는 `GITHUB_ALLOWED_USERS`)를 추가한 뒤 `docker compose up -d --force-recreate context-server`로 반영합니다.
3. 접근 게이트(`GITHUB_ALLOWED_REPO` / `GITHUB_ALLOWED_USERS`)가 모두 비어 있으면 OAuth는 자동으로 비활성화(fail-closed)됩니다.

### 5.3 직접 리버스 프록시(Caddy) 및 외부 공개 검증 체크리스트

1. 직접 443 포트를 공개하는 경우 [deploy/Caddyfile.example](../deploy/Caddyfile.example)을 기반으로 Caddy TLS 1.3 리버스 프록시를 적용하고 앞단에 WAF·IP 제한을 필수로 구성합니다.
2. 외부 네트워크(Tailscale 비활성)에서 다음 항목을 검증합니다:
   - `https://<domain>/mcp` 및 `https://<domain>/api/v1/projects/{slug}/context` 정상 인증·응답 (`200`)
   - 미인증/폐기 키 요청 `401` (OAuth 활성 시 `WWW-Authenticate` 헤더 포함), 타 프로젝트 요청 `403`
   - `https://<domain>/health`, `/ready`, `/api/v1/projects/{slug}/admin/*` 외부 차단 (`403`)
   - 관리 경로(SSH, `tcrs-admin`, 내부 `/ready`)는 Tailscale 등 내부망으로만 접근 가능함을 확인

---

## 6. 보안 하드닝 (v2.4 — 최소 권한 DB 계정 · R2 키 분리 · 협업자 회수)

### 6.1 PostgreSQL 최소 권한 계정 분리
1. 소유자 계정으로 `huginn_app`(DML 전용)과 `huginn_backup`(백업 전용)을 생성하고 최소 권한만 부여합니다:
   ```sql
   CREATE ROLE huginn_app LOGIN PASSWORD '<strong-app-pw>' NOSUPERUSER NOCREATEDB NOCREATEROLE;
   CREATE ROLE huginn_backup LOGIN PASSWORD '<strong-backup-pw>' NOSUPERUSER NOCREATEDB NOCREATEROLE;

   GRANT CONNECT ON DATABASE huginn TO huginn_app, huginn_backup;
   GRANT USAGE ON SCHEMA public TO huginn_app, huginn_backup;

   -- context-server (huginn_app)
   GRANT SELECT ON _sqlx_migrations, task_snapshot TO huginn_app;
   GRANT SELECT, INSERT ON project_members, api_credentials, task_events, oauth_clients TO huginn_app;
   GRANT SELECT, INSERT, UPDATE ON projects, tasks TO huginn_app;
   GRANT SELECT, INSERT, UPDATE (display_name) ON members TO huginn_app;
   GRANT SELECT, INSERT, DELETE ON idempotency_keys TO huginn_app;
   GRANT SELECT, INSERT, UPDATE, DELETE ON task_scopes, team_notes, oauth_auth_requests TO huginn_app;
   GRANT USAGE ON SEQUENCE task_events_id_seq TO huginn_app;

   -- backup-worker (huginn_backup)
   GRANT SELECT ON ALL TABLES IN SCHEMA public TO huginn_backup;
   GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO huginn_backup;
   GRANT INSERT, UPDATE ON backup_history TO huginn_backup;
   ```
2. `.env`에 `APP_DATABASE_URL`, `BACKUP_DATABASE_URL`, `HUGINN_SKIP_MIGRATIONS=true`를 설정하고 재시작합니다.
3. 이후 스키마 마이그레이션·관리 명령(`tcrs-admin migrate`, `key revoke-member`, `bootstrap` 등)은 `huginn_app` 계정이 아닌 **소유자 `DATABASE_URL`을 명시해 실행**합니다:
   ```sh
   docker compose exec -T -e DATABASE_URL="postgres://huginn:${POSTGRES_PASSWORD}@postgres/huginn" context-server tcrs-admin migrate
   ```

### 6.2 R2(S3) Read/Write 토큰 분리
- Cloudflare R2에서 `Object Read Only` 토큰을 별도 발급해 `.env`의 `S3_READ_ACCESS_KEY_ID`와 `S3_READ_SECRET_ACCESS_KEY`에 **쌍으로** 설정합니다. (`context-server`에는 읽기 전용 키만 주입되며 `backup-worker`는 기존 Write 토큰을 유지합니다.)

### 6.3 협업자 제외(오프보딩) 시 토큰 즉시 회수
1. GitHub 저장소에서 해당 협업자의 쓰기 권한을 먼저 제거합니다.
2. 소유자 `DATABASE_URL`로 아래 명령을 실행해 해당 프로젝트의 활성 키와 미교환 OAuth 코드를 원자적으로 일괄 폐기합니다(타 프로젝트 영향 없음):
   ```sh
   docker compose exec -T -e DATABASE_URL="postgres://huginn:${POSTGRES_PASSWORD}@postgres/huginn" context-server tcrs-admin key revoke-member <project_slug> <member_external_key>
   ```
3. 진행 중이던 OAuth 콜백이 끝난 뒤 1회 재실행해 `revoked_keys=0 deleted_oauth_codes=0`임을 확인합니다.
