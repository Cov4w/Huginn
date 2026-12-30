use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::DateTime;
use hmac::{Hmac, KeyInit, Mac};
use serde::Deserialize;
use serde_json::json;
use sha2::Sha256;
use sqlx::PgPool;
use std::{sync::Arc, time::Duration};
use tcrs_core::{complete_tasks_for_merged_pr, error};

const MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;
const MIN_SECRET_LEN: usize = 16;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct WebhookConfig {
    pub secret: Arc<str>,
    pub project: String,
    pub allowed_repo: Option<String>,
}

fn first_non_empty(primary: Option<String>, fallback: Option<String>) -> Option<String> {
    primary
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            fallback
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
}

impl WebhookConfig {
    pub fn from_env() -> Option<Self> {
        let secret = first_non_empty(std::env::var("GITHUB_WEBHOOK_SECRET").ok(), None)?;
        if secret.len() < MIN_SECRET_LEN {
            tracing::warn!(
                "GITHUB_WEBHOOK_SECRET must be at least {MIN_SECRET_LEN} bytes; webhook disabled"
            );
            return None;
        }
        let Some(project) = first_non_empty(
            std::env::var("GITHUB_WEBHOOK_PROJECT").ok(),
            std::env::var("HUGINN_OAUTH_DEFAULT_PROJECT").ok(),
        ) else {
            tracing::warn!(
                "GITHUB_WEBHOOK_PROJECT or HUGINN_OAUTH_DEFAULT_PROJECT is required; webhook disabled"
            );
            return None;
        };
        let allowed_repo = first_non_empty(
            std::env::var("GITHUB_WEBHOOK_REPO").ok(),
            std::env::var("GITHUB_ALLOWED_REPO").ok(),
        );
        Some(Self {
            secret: Arc::from(secret),
            project,
            allowed_repo,
        })
    }
}

#[derive(Clone)]
struct WebhookState {
    db: PgPool,
    cfg: Arc<WebhookConfig>,
}

pub fn router(db: PgPool, cfg: Arc<WebhookConfig>) -> Router {
    Router::new()
        .route("/webhooks/github", post(handle_github_webhook))
        .with_state(WebhookState { db, cfg })
}

pub fn verify_signature(secret: &str, body: &[u8], header: &str) -> bool {
    let Some(sig_hex) = header.strip_prefix("sha256=") else {
        return false;
    };
    let Ok(sig_bytes) = hex::decode(sig_hex) else {
        return false;
    };
    if sig_bytes.len() != 32 {
        return false;
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&sig_bytes).is_ok()
}

pub fn is_protected_branch(branch: &str) -> bool {
    matches!(branch, "main" | "master" | "develop")
}

pub fn format_pr_summary(number: u64, title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let prefix = format!("PR #{number} merged: ");
    let mut out = if trimmed.is_empty() {
        format!("PR #{number} merged")
    } else {
        format!("{prefix}{trimmed}")
    };
    if out.chars().count() > 200 {
        out = out.chars().take(197).collect::<String>() + "...";
    }
    out
}

#[derive(Deserialize)]
struct PullRequestEvent {
    action: String,
    pull_request: PullRequestPayload,
    repository: RepositoryPayload,
}

#[derive(Deserialize)]
struct PullRequestPayload {
    number: u64,
    #[serde(default)]
    merged: bool,
    #[serde(default)]
    title: String,
    head: BranchRef,
    merge_commit_sha: Option<String>,
    merged_at: Option<String>,
}

#[derive(Deserialize)]
struct BranchRef {
    #[serde(rename = "ref")]
    name: String,
    repo: Option<RepoIdOnly>,
}

#[derive(Deserialize)]
struct RepoIdOnly {
    id: u64,
}

#[derive(Deserialize)]
struct RepositoryPayload {
    id: u64,
    full_name: String,
}

fn err_response(e: tcrs_core::Error) -> Response {
    (StatusCode::from_u16(e.status).unwrap(), Json(e.body())).into_response()
}

async fn handle_github_webhook(
    State(st): State<WebhookState>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match tokio::time::timeout(WEBHOOK_TIMEOUT, process_github_webhook(st, headers, body)).await {
        Ok(res) => res,
        Err(_) => {
            tracing::warn!("github webhook timed out after 10s");
            err_response(error(504, "REQUEST_TIMEOUT"))
        }
    }
}

async fn process_github_webhook(st: WebhookState, headers: HeaderMap, body: Body) -> Response {
    let Ok(bytes) = axum::body::to_bytes(body, MAX_WEBHOOK_BODY_BYTES).await else {
        return err_response(error(413, "PAYLOAD_TOO_LARGE"));
    };
    let Some(sig) = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
    else {
        tracing::warn!("github webhook missing signature");
        return err_response(error(401, "UNAUTHORIZED"));
    };
    if !verify_signature(&st.cfg.secret, &bytes, sig) {
        tracing::warn!("github webhook invalid signature");
        return err_response(error(401, "UNAUTHORIZED"));
    }

    let event = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if event == "ping" {
        return (StatusCode::OK, Json(json!({"ok": true, "event": "ping"}))).into_response();
    }
    if event != "pull_request" {
        return (StatusCode::OK, Json(json!({"ok": true, "ignored": true}))).into_response();
    }

    let Ok(payload) = serde_json::from_slice::<PullRequestEvent>(&bytes) else {
        return err_response(error(400, "INVALID_INPUT"));
    };
    if let Some(allowed) = st.cfg.allowed_repo.as_deref()
        && !payload.repository.full_name.eq_ignore_ascii_case(allowed)
    {
        tracing::warn!(
            repo = %payload.repository.full_name,
            "github webhook rejected disallowed repository"
        );
        return err_response(error(403, "FORBIDDEN"));
    }
    if payload.action != "closed" || !payload.pull_request.merged {
        return (StatusCode::OK, Json(json!({"ok": true, "ignored": true}))).into_response();
    }
    if payload.pull_request.head.repo.as_ref().map(|r| r.id) != Some(payload.repository.id) {
        return (
            StatusCode::OK,
            Json(json!({"ok": true, "ignored": true, "reason": "fork_pr"})),
        )
            .into_response();
    }

    let branch = payload.pull_request.head.name.trim();
    if branch.is_empty() || is_protected_branch(branch) {
        return (
            StatusCode::OK,
            Json(json!({"ok": true, "ignored": true, "reason": "protected_branch"})),
        )
            .into_response();
    }

    let Some(merged_at) = payload
        .pull_request
        .merged_at
        .as_deref()
        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.to_rfc3339())
    else {
        return err_response(error(400, "INVALID_INPUT"));
    };
    let summary = format_pr_summary(payload.pull_request.number, &payload.pull_request.title);
    match complete_tasks_for_merged_pr(
        &st.db,
        &st.cfg.project,
        branch,
        &summary,
        payload.pull_request.merge_commit_sha.as_deref(),
        &merged_at,
    )
    .await
    {
        Ok(completed_tasks) => {
            tracing::info!(
                project = %st.cfg.project,
                repo = %payload.repository.full_name,
                pr = payload.pull_request.number,
                branch = %branch,
                completed = completed_tasks.len(),
                "github pr merge webhook processed"
            );
            (
                StatusCode::OK,
                Json(json!({
                    "ok": true,
                    "pr_number": payload.pull_request.number,
                    "branch": branch,
                    "completed_tasks": completed_tasks
                })),
            )
                .into_response()
        }
        Err(e) => {
            tracing::warn!(
                project = %st.cfg.project,
                branch = %branch,
                code = e.code,
                "github pr merge webhook failed"
            );
            err_response(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sign(secret: &str, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(body);
        format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[test]
    fn signature_verification_checks_hmac_and_format() {
        let secret = "0123456789abcdef0123456789abcdef";
        let body = br#"{"action":"closed"}"#;
        let valid = sign(secret, body);
        assert!(verify_signature(secret, body, &valid));
        assert!(!verify_signature(secret, br#"{"action":"opened"}"#, &valid));
        assert!(!verify_signature("wrong-secret-0123456789", body, &valid));
        assert!(!verify_signature(secret, body, "sha1=deadbeef"));
        assert!(!verify_signature(secret, body, "sha256=not-hex"));
    }

    #[test]
    fn env_fallback_skips_empty_compose_strings() {
        assert_eq!(
            first_non_empty(Some("".into()), Some("jobscord".into())).as_deref(),
            Some("jobscord")
        );
        assert_eq!(
            first_non_empty(Some("   ".into()), Some("Cov4w/jobscord".into())).as_deref(),
            Some("Cov4w/jobscord")
        );
        assert_eq!(
            first_non_empty(Some("custom".into()), Some("fallback".into())).as_deref(),
            Some("custom")
        );
        assert_eq!(first_non_empty(Some("".into()), Some("".into())), None);
    }

    #[test]
    fn protected_branches_and_summary_sanitization() {
        assert!(is_protected_branch("main"));
        assert!(is_protected_branch("master"));
        assert!(is_protected_branch("develop"));
        assert!(!is_protected_branch("feat/login-api"));

        let s = format_pr_summary(42, "feat:\t로그인\n구현\x07완료");
        assert_eq!(s, "PR #42 merged: feat: 로그인 구현 완료");

        let long = "가".repeat(250);
        let trunc = format_pr_summary(7, &long);
        assert_eq!(trunc.chars().count(), 200);
        assert!(trunc.ends_with("..."));
    }
}
