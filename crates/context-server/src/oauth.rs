use crate::provision_oauth_token_in_tx;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use url::Url;

const DEFAULT_TOKEN_TTL_DAYS: i32 = 30;
const STATE_COOKIE: &str = "huginn_oauth_state";
const WEB_CONNECT_SENTINEL: &str = "__web_connect__";

pub fn parse_token_ttl_days(raw: Option<&str>) -> i32 {
    raw.and_then(|s| s.trim().parse::<i32>().ok())
        .map(|d| d.clamp(1, 30))
        .unwrap_or(DEFAULT_TOKEN_TTL_DAYS)
}

#[derive(Clone, Debug)]
pub struct OAuthConfig {
    pub public_base_url: String,
    pub github_client_id: String,
    pub github_client_secret: String,
    pub default_project: String,
    pub allowed_repo: Option<String>,
    pub allowed_users: HashSet<String>,
    pub github_oauth_base: String,
    pub github_api_base: String,
    pub token_ttl_days: i32,
}

impl OAuthConfig {
    pub fn from_env() -> Option<Self> {
        let public_base_url = std::env::var("HUGINN_PUBLIC_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| {
                s.starts_with("https://")
                    || s.starts_with("http://127.0.0.1")
                    || s.starts_with("http://localhost")
            })?;
        let github_client_id = std::env::var("GITHUB_CLIENT_ID")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())?;
        let github_client_secret = std::env::var("GITHUB_CLIENT_SECRET")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())?;
        let default_project = std::env::var("HUGINN_OAUTH_DEFAULT_PROJECT")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| valid_slug(s))?;
        let allowed_repo = std::env::var("GITHUB_ALLOWED_REPO")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| valid_repo(s));
        let allowed_users: HashSet<String> = std::env::var("GITHUB_ALLOWED_USERS")
            .ok()
            .map(|s| {
                s.split(',')
                    .map(|u| u.trim().to_ascii_lowercase())
                    .filter(|u| !u.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        // Fail closed: require at least one authorization gate (repo or explicit allowlist)
        if allowed_repo.is_none() && allowed_users.is_empty() {
            tracing::warn!(
                "GitHub OAuth disabled: set GITHUB_ALLOWED_REPO or GITHUB_ALLOWED_USERS"
            );
            return None;
        }
        let github_oauth_base = std::env::var("GITHUB_OAUTH_BASE")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://github.com".into());
        let github_api_base = std::env::var("GITHUB_API_BASE")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://api.github.com".into());
        let token_ttl_days =
            parse_token_ttl_days(std::env::var("HUGINN_OAUTH_TOKEN_TTL_DAYS").ok().as_deref());
        Some(Self {
            public_base_url,
            github_client_id,
            github_client_secret,
            default_project,
            allowed_repo,
            allowed_users,
            github_oauth_base,
            github_api_base,
            token_ttl_days,
        })
    }

    pub fn token_ttl_secs(&self) -> u64 {
        (self.token_ttl_days.clamp(1, 30) as u64) * 86_400
    }

    pub fn resource_metadata_url(&self) -> String {
        format!(
            "{}/.well-known/oauth-protected-resource",
            self.public_base_url
        )
    }

    pub fn www_authenticate_header(&self) -> String {
        format!(
            "Bearer resource_metadata=\"{}\"",
            self.resource_metadata_url()
        )
    }
}

struct RegLimiter {
    tokens: f64,
    last: Instant,
}

impl RegLimiter {
    fn new() -> Self {
        Self {
            tokens: 10.0,
            last: Instant::now(),
        }
    }
    fn allow(&mut self) -> bool {
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * (10.0 / 60.0)).min(10.0);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
struct OAuthState {
    db: PgPool,
    pepper: Arc<str>,
    cfg: Arc<OAuthConfig>,
    http: Client,
    reg_limiter: Arc<Mutex<RegLimiter>>,
}

pub fn router(db: PgPool, pepper: Arc<str>, cfg: Arc<OAuthConfig>) -> Router {
    let mut builder = Client::builder().timeout(Duration::from_secs(10));
    if cfg.github_oauth_base.starts_with("http://127.0.0.1")
        || cfg.github_oauth_base.starts_with("http://localhost")
    {
        builder = builder.no_proxy();
    }
    let http = builder.build().expect("build oauth http client");
    let state = OAuthState {
        db,
        pepper,
        cfg,
        http,
        reg_limiter: Arc::new(Mutex::new(RegLimiter::new())),
    };
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(protected_resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_metadata),
        )
        .route("/oauth/register", post(register_client))
        .route("/oauth/connect", get(web_connect))
        .route("/oauth/authorize", get(authorize))
        .route("/oauth/authorize/confirm", post(authorize_confirm))
        .route("/oauth/github/callback", get(github_callback))
        .route("/oauth/token", post(exchange_token))
        .with_state(state)
}

pub async fn cleanup_oauth_requests(db: &PgPool) -> Result<u64, sqlx::Error> {
    let res =
        sqlx::query("DELETE FROM oauth_auth_requests WHERE expires_at < NOW() - INTERVAL '1 hour'")
            .execute(db)
            .await?;
    Ok(res.rows_affected())
}

fn valid_slug(s: &str) -> bool {
    (3..=64).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_repo(s: &str) -> bool {
    let Some((owner, repo)) = s.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && !repo.is_empty()
        && !repo.contains('/')
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && repo
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

pub fn is_allowed_redirect_uri(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    match parsed.scheme() {
        "http" => matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        "https" => matches!(parsed.host_str(), Some("claude.ai" | "chatgpt.com")),
        "cursor" | "vscode" | "antigravity" | "windsurf" => true,
        _ => false,
    }
}

fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for raw in headers.get_all(header::COOKIE).iter() {
        let Ok(s) = raw.to_str() else { continue };
        for part in s.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

pub fn verify_pkce_s256(code_verifier: &str, expected_challenge: &str) -> bool {
    if !(43..=128).contains(&code_verifier.len()) {
        return false;
    }
    let computed = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
    computed == expected_challenge
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn oauth_error(status: StatusCode, code: &str, desc: &str) -> Response {
    (
        status,
        Json(json!({
            "error": code,
            "error_description": desc,
        })),
    )
        .into_response()
}

async fn protected_resource_metadata(State(st): State<OAuthState>) -> Json<serde_json::Value> {
    Json(json!({
        "resource": format!("{}/mcp", st.cfg.public_base_url),
        "authorization_servers": [st.cfg.public_base_url],
        "bearer_methods_supported": ["header"],
        "scopes_supported": ["mcp"]
    }))
}

async fn authorization_server_metadata(State(st): State<OAuthState>) -> Json<serde_json::Value> {
    let base = &st.cfg.public_base_url;
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    }))
}

#[derive(Deserialize)]
struct RegisterRequest {
    client_name: Option<String>,
    redirect_uris: Vec<String>,
}

async fn register_client(
    State(st): State<OAuthState>,
    Json(req): Json<RegisterRequest>,
) -> Response {
    if !st
        .reg_limiter
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow()
    {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "registration rate limit exceeded",
        );
    }
    if req.redirect_uris.is_empty()
        || req.redirect_uris.len() > 8
        || !req
            .redirect_uris
            .iter()
            .all(|u| u.len() <= 512 && is_allowed_redirect_uri(u))
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uris must contain 1..=8 allowed loopback, https, or IDE callback URIs",
        );
    }
    let client_name = req
        .client_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 80 && !s.chars().any(char::is_control))
        .unwrap_or("mcp-client")
        .to_owned();
    let client_id = format!(
        "huginn_cli_{}",
        URL_SAFE_NO_PAD.encode(rand::random::<[u8; 18]>())
    );
    if let Err(e) = sqlx::query(
        "INSERT INTO oauth_clients(client_id, client_name, redirect_uris) VALUES($1, $2, $3)",
    )
    .bind(&client_id)
    .bind(&client_name)
    .bind(&req.redirect_uris)
    .execute(&st.db)
    .await
    {
        tracing::error!(error = %e, "failed to persist oauth client");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "failed to register client",
        );
    }
    (
        StatusCode::CREATED,
        Json(json!({
            "client_id": client_id,
            "client_name": client_name,
            "redirect_uris": req.redirect_uris,
            "grant_types": ["authorization_code"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        })),
    )
        .into_response()
}

/// Self-service browser flow for MCP clients that do not support OAuth 2.1 DCR (e.g. Antigravity CLI, Gemini CLI).
async fn web_connect(State(st): State<OAuthState>) -> Response {
    if !st
        .reg_limiter
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .allow()
    {
        return oauth_error(
            StatusCode::TOO_MANY_REQUESTS,
            "temporarily_unavailable",
            "too many connect attempts; retry shortly",
        );
    }
    let internal_state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>());
    let mut tx = match st.db.begin().await {
        Ok(tx) => tx,
        Err(e) => {
            tracing::error!(error = %e, "failed to begin web_connect tx");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "db error",
            );
        }
    };
    if let Err(e) = sqlx::query(
        "INSERT INTO oauth_clients(client_id, client_name, redirect_uris)
         VALUES($1, 'Huginn Web Connect', ARRAY[$1])
         ON CONFLICT(client_id) DO NOTHING",
    )
    .bind(WEB_CONNECT_SENTINEL)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %e, "failed to ensure web_connect sentinel client");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "db error",
        );
    }
    if let Err(e) = sqlx::query(
        "INSERT INTO oauth_auth_requests(state, client_id, redirect_uri, client_state, code_challenge, project_slug, expires_at)
         VALUES($1, $2, $2, NULL, 'web_connect', $3, NOW() + INTERVAL '10 minutes')",
    )
    .bind(&internal_state)
    .bind(WEB_CONNECT_SENTINEL)
    .bind(&st.cfg.default_project)
    .execute(&mut *tx)
    .await
    {
        tracing::error!(error = %e, "failed to store web_connect state");
        return oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "db error");
    }
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "failed to commit web_connect tx");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "db error",
        );
    }

    let secure = if st.cfg.public_base_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{STATE_COOKIE}={internal_state}; HttpOnly; SameSite=Lax; Path=/oauth; Max-Age=600{secure}"
    );
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Connect Huginn MCP</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:520px;margin:48px auto;padding:0 16px;line-height:1.5\">\
         <h2>Connect Huginn MCP</h2>\
         <p>Sign in with GitHub to issue your personal {days}-day Bearer token for <strong>{project}</strong> (for Antigravity CLI, Gemini CLI, or any header-based MCP client).</p>\
         <form method=\"POST\" action=\"/oauth/authorize/confirm\">\
         <input type=\"hidden\" name=\"state\" value=\"{state}\">\
         <button type=\"submit\" style=\"padding:10px 18px;font-size:15px;cursor:pointer\">Continue with GitHub</button>\
         </form></body></html>",
        days = st.cfg.token_ttl_days,
        project = html_escape(&st.cfg.default_project),
        state = html_escape(&internal_state),
    );
    let mut resp = (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Html(body),
    )
        .into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    client_id: String,
    redirect_uri: String,
    response_type: String,
    code_challenge: String,
    code_challenge_method: Option<String>,
    state: Option<String>,
    resource: Option<String>,
}

async fn authorize(State(st): State<OAuthState>, Query(q): Query<AuthorizeQuery>) -> Response {
    if q.response_type != "code" {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_response_type",
            "only response_type=code is supported",
        );
    }
    let expected_resource = format!("{}/mcp", st.cfg.public_base_url);
    if let Some(res) = q.resource.as_deref()
        && res.trim_end_matches('/') != expected_resource
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "resource does not match this MCP server",
        );
    }
    if q.code_challenge_method.as_deref() != Some("S256")
        || !(43..=128).contains(&q.code_challenge.len())
        || !q
            .code_challenge
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "PKCE S256 code_challenge is required",
        );
    }
    let Ok(Some((client_name, uris))): Result<Option<(String, Vec<String>)>, _> =
        sqlx::query_as("SELECT client_name, redirect_uris FROM oauth_clients WHERE client_id = $1")
            .bind(&q.client_id)
            .fetch_optional(&st.db)
            .await
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_client",
            "unknown client_id",
        );
    };
    if !uris.iter().any(|u| u == &q.redirect_uri) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "redirect_uri does not match registered client",
        );
    }
    let internal_state = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>());
    if let Err(e) = sqlx::query(
        "INSERT INTO oauth_auth_requests(state, client_id, redirect_uri, client_state, code_challenge, project_slug, expires_at)
         VALUES($1, $2, $3, $4, $5, $6, NOW() + INTERVAL '10 minutes')",
    )
    .bind(&internal_state)
    .bind(&q.client_id)
    .bind(&q.redirect_uri)
    .bind(&q.state)
    .bind(&q.code_challenge)
    .bind(&st.cfg.default_project)
    .execute(&st.db)
    .await
    {
        tracing::error!(error = %e, "failed to store oauth_auth_request");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "failed to initiate authorization",
        );
    }

    let secure = if st.cfg.public_base_url.starts_with("https://") {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{STATE_COOKIE}={internal_state}; HttpOnly; SameSite=Lax; Path=/oauth; Max-Age=600{secure}"
    );
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Authorize Huginn MCP</title></head>\
         <body style=\"font-family:system-ui,sans-serif;max-width:480px;margin:48px auto;padding:0 16px\">\
         <h2>Authorize MCP Client</h2>\
         <p><strong>Client:</strong> {client}</p>\
         <p><strong>Project:</strong> {project}</p>\
         <p><strong>Callback:</strong> <code>{redirect}</code></p>\
         <form method=\"POST\" action=\"/oauth/authorize/confirm\">\
         <input type=\"hidden\" name=\"state\" value=\"{state}\">\
         <button type=\"submit\" style=\"padding:10px 18px;font-size:15px;cursor:pointer\">Continue with GitHub</button>\
         </form></body></html>",
        client = html_escape(&client_name),
        project = html_escape(&st.cfg.default_project),
        redirect = html_escape(&q.redirect_uri),
        state = html_escape(&internal_state),
    );
    let mut resp = (StatusCode::OK, Html(body)).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, hv);
    }
    resp
}

async fn authorize_confirm(
    State(st): State<OAuthState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > 4096 {
        return oauth_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "body too large",
        );
    }
    let Some(internal_state) = url::form_urlencoded::parse(&body)
        .find(|(k, _)| k == "state")
        .map(|(_, v)| v.into_owned())
    else {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_request", "missing state");
    };
    if extract_cookie(&headers, STATE_COOKIE) != Some(internal_state.as_str()) {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "access_denied",
            "oauth browser session state mismatch",
        );
    }
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM oauth_auth_requests WHERE state = $1 AND auth_code IS NULL AND NOT consumed AND expires_at > NOW())",
    )
    .bind(&internal_state)
    .fetch_one(&st.db)
    .await
    .unwrap_or(false);
    if !exists {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "oauth state expired or invalid",
        );
    }

    let scope = if st.cfg.allowed_repo.is_some() {
        "read:user repo"
    } else {
        "read:user"
    };
    let callback_uri = format!("{}/oauth/github/callback", st.cfg.public_base_url);
    let Ok(mut gh_url) = Url::parse(&format!(
        "{}/login/oauth/authorize",
        st.cfg.github_oauth_base
    )) else {
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "invalid github oauth url",
        );
    };
    gh_url
        .query_pairs_mut()
        .append_pair("client_id", &st.cfg.github_client_id)
        .append_pair("redirect_uri", &callback_uri)
        .append_pair("scope", scope)
        .append_pair("state", &internal_state);
    Redirect::to(gh_url.as_str()).into_response()
}

#[derive(Deserialize)]
struct GithubCallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct GithubTokenResponse {
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    id: u64,
    login: String,
    name: Option<String>,
}

#[derive(Deserialize)]
struct GithubRepo {
    permissions: Option<GithubRepoPermissions>,
}

#[derive(Deserialize)]
struct GithubRepoPermissions {
    #[serde(default)]
    admin: bool,
    #[serde(default)]
    maintain: bool,
    #[serde(default)]
    push: bool,
}

async fn github_callback(
    State(st): State<OAuthState>,
    headers: HeaderMap,
    Query(q): Query<GithubCallbackQuery>,
) -> Response {
    if let Some(err) = q.error {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "access_denied",
            &format!("GitHub OAuth denied: {err}"),
        );
    }
    let (Some(gh_code), Some(internal_state)) = (q.code, q.state) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "missing code or state",
        );
    };
    if extract_cookie(&headers, STATE_COOKIE) != Some(internal_state.as_str()) {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "access_denied",
            "oauth browser session state mismatch",
        );
    }
    let row: Option<(String, Option<String>, String)> = match sqlx::query_as(
        "SELECT redirect_uri, client_state, project_slug FROM oauth_auth_requests
         WHERE state = $1 AND auth_code IS NULL AND NOT consumed AND expires_at > NOW()",
    )
    .bind(&internal_state)
    .fetch_optional(&st.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(error = %e, "db error looking up oauth state");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "db error",
            );
        }
    };
    let Some((redirect_uri, client_state, project_slug)) = row else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "oauth state expired or already used",
        );
    };

    // Exchange GitHub code for GitHub access token
    let token_url = format!("{}/login/oauth/access_token", st.cfg.github_oauth_base);
    let callback_uri = format!("{}/oauth/github/callback", st.cfg.public_base_url);
    let Ok(tok_resp) = st
        .http
        .post(&token_url)
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, "Huginn-MCP/1.0")
        .form(&[
            ("client_id", st.cfg.github_client_id.as_str()),
            ("client_secret", st.cfg.github_client_secret.as_str()),
            ("code", gh_code.as_str()),
            ("redirect_uri", callback_uri.as_str()),
        ])
        .send()
        .await
    else {
        return oauth_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "failed to contact GitHub token endpoint",
        );
    };
    let Ok(gh_tok) = tok_resp.json::<GithubTokenResponse>().await else {
        return oauth_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "invalid GitHub token response",
        );
    };
    let Some(gh_access_token) = gh_tok.access_token else {
        return oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_grant",
            "GitHub rejected authorization code",
        );
    };

    // Fetch authenticated GitHub user
    let user_url = format!("{}/user", st.cfg.github_api_base);
    let Ok(user_resp) = st
        .http
        .get(&user_url)
        .header(header::USER_AGENT, "Huginn-MCP/1.0")
        .header(header::ACCEPT, "application/vnd.github+json")
        .bearer_auth(&gh_access_token)
        .send()
        .await
    else {
        return oauth_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "failed to fetch GitHub user profile",
        );
    };
    if !user_resp.status().is_success() {
        return oauth_error(
            StatusCode::UNAUTHORIZED,
            "invalid_grant",
            "GitHub user lookup failed",
        );
    }
    let Ok(gh_user) = user_resp.json::<GithubUser>().await else {
        return oauth_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "invalid GitHub user payload",
        );
    };
    let login_lower = gh_user.login.trim().to_ascii_lowercase();
    if login_lower.is_empty() || login_lower.len() > 64 {
        return oauth_error(
            StatusCode::FORBIDDEN,
            "access_denied",
            "invalid GitHub login",
        );
    }

    // Verify authorization: explicit allowlist (numeric GitHub ID or login) OR collaborator write/maintain/admin permission on GITHUB_ALLOWED_REPO
    let id_str = gh_user.id.to_string();
    let mut authorized =
        st.cfg.allowed_users.contains(&id_str) || st.cfg.allowed_users.contains(&login_lower);
    if !authorized && let Some(repo) = st.cfg.allowed_repo.as_deref() {
        let repo_url = format!("{}/repos/{repo}", st.cfg.github_api_base);
        if let Ok(repo_resp) = st
            .http
            .get(&repo_url)
            .header(header::USER_AGENT, "Huginn-MCP/1.0")
            .header(header::ACCEPT, "application/vnd.github+json")
            .bearer_auth(&gh_access_token)
            .send()
            .await
            && repo_resp.status().is_success()
            && let Ok(meta) = repo_resp.json::<GithubRepo>().await
            && let Some(perms) = meta.permissions
            && (perms.push || perms.maintain || perms.admin)
        {
            authorized = true;
        }
    }
    if !authorized {
        tracing::warn!(github_id = gh_user.id, github_login = %login_lower, "rejected unauthorized GitHub OAuth login");
        return oauth_error(
            StatusCode::FORBIDDEN,
            "access_denied",
            "your GitHub account does not have collaborator push access to this Huginn project",
        );
    }

    // Bind member identity to immutable numeric GitHub user ID (never collides with manually bootstrapped ADMIN keys)
    let external_key = format!("gh:{}", gh_user.id);
    let base_name = gh_user
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&gh_user.login);
    let display_name: String = format!("{base_name} (@{})", gh_user.login)
        .chars()
        .take(80)
        .collect();
    // Self-service browser flow: consume state + issue 30-day token atomically and show copyable mcp_config.json
    if redirect_uri == WEB_CONNECT_SENTINEL {
        let mut tx = match st.db.begin().await {
            Ok(tx) => tx,
            Err(_) => {
                return oauth_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "db error",
                );
            }
        };
        let consumed = match sqlx::query(
            "UPDATE oauth_auth_requests
             SET consumed = TRUE, github_login = $2, github_name = $3
             WHERE state = $1 AND auth_code IS NULL AND NOT consumed AND expires_at > NOW()",
        )
        .bind(&internal_state)
        .bind(&external_key)
        .bind(&display_name)
        .execute(&mut *tx)
        .await
        {
            Ok(r) => r.rows_affected(),
            Err(e) => {
                tracing::error!(error = %e, "failed to consume web_connect state");
                return oauth_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "db error",
                );
            }
        };
        if consumed != 1 {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "oauth state expired or already used",
            );
        }
        let raw_token = match provision_oauth_token_in_tx(
            &mut tx,
            &st.pepper,
            &project_slug,
            &external_key,
            display_name.clone(),
            st.cfg.token_ttl_days,
        )
        .await
        {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(code = e.code, "failed to provision web_connect token");
                return oauth_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "server_error",
                    "failed to issue token",
                );
            }
        };
        if let Err(e) = tx.commit().await {
            tracing::error!(error = %e, "failed to commit web_connect token");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "db error",
            );
        }
        tracing::info!(
            project = %project_slug,
            github_login = %external_key,
            "issued github web-connect bearer token"
        );
        let mcp_url = format!("{}/mcp", st.cfg.public_base_url);
        let snippet = serde_json::to_string_pretty(&json!({
            "huginn": {
                "url": mcp_url,
                "headers": {
                    "Authorization": format!("Bearer {raw_token}")
                }
            }
        }))
        .unwrap_or_default();
        let body = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Huginn MCP Connected</title></head>\
             <body style=\"font-family:system-ui,sans-serif;max-width:680px;margin:40px auto;padding:0 16px;line-height:1.5\">\
             <h2>Huginn MCP Token Ready</h2>\
             <p><strong>Account:</strong> {name} (<code>{ext}</code>) · <strong>Project:</strong> <code>{proj}</code> · <strong>Expires:</strong> {days} days</p>\
             <p style=\"color:#b45309\"><strong>Shown once:</strong> Add this under <code>mcpServers</code> in <code>~/.gemini/config/mcp_config.json</code> (permissions <code>chmod 600</code>). Never commit tokens to Git.</p>\
             <pre id=\"cfg\" style=\"background:#111827;color:#f9fafb;padding:14px;border-radius:8px;overflow:auto\">{snippet}</pre>\
             <button onclick=\"navigator.clipboard.writeText(document.getElementById('cfg').textContent).then(()=>this.textContent='Copied!')\" style=\"padding:8px 16px;font-size:14px;cursor:pointer\">Copy JSON</button>\
             </body></html>",
            name = html_escape(&display_name),
            ext = html_escape(&external_key),
            proj = html_escape(&project_slug),
            days = st.cfg.token_ttl_days,
            snippet = html_escape(&snippet),
        );
        return (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::REFERRER_POLICY, "no-referrer"),
            ],
            Html(body),
        )
            .into_response();
    }

    let huginn_code = URL_SAFE_NO_PAD.encode(rand::random::<[u8; 24]>());
    let updated = match sqlx::query(
        "UPDATE oauth_auth_requests
         SET auth_code = $2, github_login = $3, github_name = $4, expires_at = NOW() + INTERVAL '5 minutes'
         WHERE state = $1 AND auth_code IS NULL AND NOT consumed AND expires_at > NOW()",
    )
    .bind(&internal_state)
    .bind(&huginn_code)
    .bind(&external_key)
    .bind(&display_name)
    .execute(&st.db)
    .await
    {
        Ok(r) => r.rows_affected(),
        Err(e) => {
            tracing::error!(error = %e, "failed to store issued auth_code");
            return oauth_error(StatusCode::INTERNAL_SERVER_ERROR, "server_error", "db error");
        }
    };
    if updated != 1 {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "oauth state expired or already finalized",
        );
    }

    let Ok(mut target) = Url::parse(&redirect_uri) else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            "malformed redirect_uri",
        );
    };
    {
        let mut qp = target.query_pairs_mut();
        qp.append_pair("code", &huginn_code);
        if let Some(cs) = client_state.as_deref() {
            qp.append_pair("state", cs);
        }
    }
    Redirect::temporary(target.as_str()).into_response()
}

#[derive(Deserialize)]
struct TokenRequest {
    grant_type: String,
    code: String,
    code_verifier: String,
    redirect_uri: String,
    client_id: String,
    resource: Option<String>,
}

#[derive(Serialize)]
struct TokenResponse {
    access_token: String,
    token_type: &'static str,
    expires_in: u64,
    scope: &'static str,
}

async fn exchange_token(State(st): State<OAuthState>, headers: HeaderMap, body: Bytes) -> Response {
    if body.len() > 16 * 1024 {
        return oauth_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "invalid_request",
            "body too large",
        );
    }
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("application/json"));
    let req: TokenRequest = if is_json {
        match serde_json::from_slice(&body) {
            Ok(v) => v,
            Err(_) => {
                return oauth_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "invalid JSON token request",
                );
            }
        }
    } else {
        let pairs: std::collections::HashMap<String, String> = url::form_urlencoded::parse(&body)
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        let (
            Some(grant_type),
            Some(code),
            Some(code_verifier),
            Some(redirect_uri),
            Some(client_id),
        ) = (
            pairs.get("grant_type").cloned(),
            pairs.get("code").cloned(),
            pairs.get("code_verifier").cloned(),
            pairs.get("redirect_uri").cloned(),
            pairs.get("client_id").cloned(),
        )
        else {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "missing required token parameters",
            );
        };
        TokenRequest {
            grant_type,
            code,
            code_verifier,
            redirect_uri,
            client_id,
            resource: pairs.get("resource").cloned(),
        }
    };

    if req.grant_type != "authorization_code" {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only authorization_code is supported",
        );
    }
    let expected_resource = format!("{}/mcp", st.cfg.public_base_url);
    if let Some(res) = req.resource.as_deref()
        && res.trim_end_matches('/') != expected_resource
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_target",
            "resource does not match this MCP server",
        );
    }

    let mut tx = match st.db.begin().await {
        Ok(tx) => tx,
        Err(_) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "db error",
            );
        }
    };
    let row: Option<(String, String, String, String, String, String)> = match sqlx::query_as(
        "SELECT state, client_id, redirect_uri, code_challenge, project_slug,
                COALESCE(github_login, '')
         FROM oauth_auth_requests
         WHERE auth_code = $1 AND NOT consumed AND expires_at > NOW()
         FOR UPDATE",
    )
    .bind(&req.code)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(r) => r,
        Err(_) => {
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "db error",
            );
        }
    };
    let Some((state_key, client_id, redirect_uri, code_challenge, project_slug, github_login)) =
        row
    else {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "authorization code invalid, expired, or already used",
        );
    };
    if client_id != req.client_id
        || redirect_uri != req.redirect_uri
        || github_login.is_empty()
        || !verify_pkce_s256(&req.code_verifier, &code_challenge)
    {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "client_id, redirect_uri, or PKCE code_verifier mismatch",
        );
    }
    let github_name: String = match sqlx::query_scalar(
        "UPDATE oauth_auth_requests SET consumed = TRUE WHERE state = $1
         RETURNING COALESCE(github_name, $2)",
    )
    .bind(&state_key)
    .bind(&github_login)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(name) => name,
        Err(e) => {
            tracing::error!(error = %e, "failed to consume oauth authorization code");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "db error",
            );
        }
    };

    let raw_token = match provision_oauth_token_in_tx(
        &mut tx,
        &st.pepper,
        &project_slug,
        &github_login,
        github_name,
        st.cfg.token_ttl_days,
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(code = e.code, "failed to provision oauth token");
            return oauth_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "server_error",
                "failed to issue token",
            );
        }
    };
    if let Err(e) = tx.commit().await {
        tracing::error!(error = %e, "failed to commit oauth token transaction");
        return oauth_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "db error",
        );
    }
    tracing::info!(
        project = %project_slug,
        github_login = %github_login,
        "issued github oauth bearer token"
    );
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(TokenResponse {
            access_token: raw_token,
            token_type: "Bearer",
            expires_in: st.cfg.token_ttl_secs(),
            scope: "mcp",
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_uri_allowlist_blocks_unsafe_schemes() {
        assert!(is_allowed_redirect_uri("http://127.0.0.1:4321/callback"));
        assert!(is_allowed_redirect_uri("http://localhost:8080/cb"));
        assert!(is_allowed_redirect_uri("http://[::1]:5555/cb"));
        assert!(is_allowed_redirect_uri(
            "https://claude.ai/api/mcp/auth_callback"
        ));
        assert!(is_allowed_redirect_uri(
            "cursor://anysphere.cursor-mcp/oauth/callback"
        ));

        assert!(!is_allowed_redirect_uri("http://evil.example.com/cb"));
        assert!(!is_allowed_redirect_uri("https://evil.example.com/cb"));
        assert!(!is_allowed_redirect_uri("javascript:alert(1)"));
        assert!(!is_allowed_redirect_uri("data:text/html,hi"));
        assert!(!is_allowed_redirect_uri("not a url"));
    }

    #[test]
    fn pkce_s256_verification() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        assert!(verify_pkce_s256(verifier, &challenge));
        assert!(!verify_pkce_s256(
            "wrong-verifier-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            &challenge
        ));
        assert!(!verify_pkce_s256("too-short", &challenge));
    }

    #[test]
    fn token_ttl_days_parses_and_clamps() {
        assert_eq!(parse_token_ttl_days(None), 30);
        assert_eq!(parse_token_ttl_days(Some("")), 30);
        assert_eq!(parse_token_ttl_days(Some("0")), 1);
        assert_eq!(parse_token_ttl_days(Some("7")), 7);
        assert_eq!(parse_token_ttl_days(Some("90")), 30);
    }
}
