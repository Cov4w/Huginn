# AI Agent MCP 연동 및 Hook 설정 템플릿

본 문서는 이기종 AI 개발 환경(**Claude Code**, **OpenAI Codex CLI**, **Cursor**, **Antigravity**, **Gemini CLI**)에서 Huginn(TCRS) 서버에 연결하고, `AGENTS.md` 행동 규칙을 Hook으로 보완하기 위한 표준 설정 예시를 제공합니다.

> **주의 (`Stop` 훅 오완료 방지)**: 단순 세션 종료(`Stop`) 훅에서 `complete_task`를 자동 호출하지 마십시오. 작업이 실제로 완료되고 변경 파일·테스트 결과가 확인된 경우에만 `complete_task`를 호출합니다.

---

## 0. GitHub OAuth 2.1 연동 (권장 — API Key 전달 불필요)

서버에 GitHub OAuth(`GITHUB_CLIENT_ID`, `GITHUB_ALLOWED_REPO` 등)가 활성화된 경우, 팀원은 별도 API 키나 환경 변수 없이 **URL 1개**만 등록하고 브라우저에서 동의 → GitHub 로그인을 완료하면 자동 인증됩니다.

- **Claude Code**:
  ```sh
  claude mcp add --transport http huginn "https://<your-domain>/mcp"
  ```
- **OpenAI Codex CLI** (`~/.codex/config.toml`):
  ```toml
  [mcp_servers.huginn]
  url = "https://<your-domain>/mcp"
  ```
  등록 후 `codex mcp login huginn` 실행
- **Cursor**: MCP 설정에 원격 HTTP URL `https://<your-domain>/mcp` 추가 후 브라우저 OAuth 로그인 진행
- **Antigravity / Gemini CLI** (커스텀 HTTP 서버에 OAuth 2.1 자동 팝업이 없는 클라이언트):
  1. 브라우저에서 `https://<your-domain>/oauth/connect` 접속 → **Continue with GitHub**
  2. 화면에 1회 표시되는 `mcpServers.huginn` JSON을 `~/.gemini/config/mcp_config.json`에 복사(`chmod 600`) 후 `/mcp`에서 재연결

---

## 1. 수동 API Key 연동 시 공통 환경 변수

팀원은 본인의 API Key와 서버 주소만 환경 변수로 설정합니다 (도메인 연결 전 로컬/SSH 터널 시 `http://127.0.0.1:18765`, 도메인 연결 후 `https://<your-domain>`):

```sh
export TCRS_SERVER_URL="http://127.0.0.1:18765"
export TCRS_API_KEY="tcrs_live_xxxxxxxx_..."
```

---

## 2. Claude Code

### 2.1 Streamable HTTP MCP 등록

```sh
claude mcp add --transport http huginn "${TCRS_SERVER_URL}/mcp" \
  --header "Authorization: Bearer ${TCRS_API_KEY}"
```

### 2.2 `PreToolUse` 편집 전 영수증 확인 훅 예시 (`.claude/settings.json`)

로컬 영수증(`~/.tcrs/receipts/<project>.json`)이 없는 상태에서 파일 편집 도구(`Edit`/`Write`)를 호출할 때 사전 등록을 안내합니다.

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Edit|Write",
        "hooks": [
          {
            "type": "command",
            "command": "test -f \"$HOME/.tcrs/receipts/project-tcrs-main.json\" || { echo 'TCRS: start_task 예약 후 파일을 수정하세요.' >&2; exit 2; }"
          }
        ]
      }
    ]
  }
}
```

---

## 3. OpenAI Codex CLI

### 3.1 Streamable HTTP MCP 등록

```sh
codex mcp add huginn \
  --url "${TCRS_SERVER_URL}/mcp" \
  --bearer-token-env-var TCRS_API_KEY
```

### 3.2 `.codex/hooks.json` 예시 (선택)

`AGENTS.md`가 네이티브로 자동 로드되며, 필요 시 도구 실행 전 가드 훅을 추가할 수 있습니다.

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Write|Edit",
        "hooks": [
          {
            "type": "command",
            "command": "test -f \"$HOME/.tcrs/receipts/project-tcrs-main.json\" || { echo 'TCRS: start_task 예약 후 수정하세요.' >&2; exit 2; }"
          }
        ]
      }
    ]
  }
}
```

---

## 4. Gemini CLI / REST 직접 연동

- **Gemini CLI**: 설정의 `mcpServers.huginn.httpUrl`에 `${TCRS_SERVER_URL}/mcp`, `headers.Authorization`에 `Bearer ${TCRS_API_KEY}`를 등록합니다.
- **로컬 LLM (Ollama 등) / 스크립트**: MCP 미지원 환경에서는 REST API(`/api/v1/projects/{project_id}/context`, `/tasks/start`, `/tasks/{id}/complete`)를 `Idempotency-Key` 헤더와 함께 직접 호출합니다.
