mod auth;
mod bridge;
mod config;

use auth::{
    exchange_github_oauth_code, now_unix_secs, sign_payload, verify_user_session,
    OAuthState, UserSession,
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Form, Json, Router,
};
use bridge::SessionManager;
use config::{is_redirect_uri_allowed, CloudConfig};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tower_http::cors::{AllowOrigin, CorsLayer};
use sha2::{Digest, Sha256};
use base64::Engine;

#[derive(Clone)]
struct AppState {
    config: Arc<CloudConfig>,
    http: reqwest::Client,
    sessions: SessionManager,
    oauth_states: Arc<Mutex<HashMap<String, OAuthState>>>,
    pending_codes: Arc<Mutex<HashMap<String, PendingCode>>>,
    refresh_tokens: Arc<Mutex<HashMap<String, RefreshGrant>>>,
}

#[derive(Debug, Clone)]
struct PendingCode {
    session: UserSession,
    exp: u64,
    redirect_uri: String,
    code_challenge: Option<String>,
}

#[derive(Debug, Clone)]
struct RefreshGrant {
    github_user_id: u64,
    github_login: String,
    exp: u64,
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    redirect_uri: Option<String>,
    state: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

#[derive(Deserialize)]
struct TokenForm {
    grant_type: Option<String>,
    code: Option<String>,
    redirect_uri: Option<String>,
    code_verifier: Option<String>,
    refresh_token: Option<String>,
}

#[tokio::main]
async fn main() {
    let config = match CloudConfig::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("[storm-cloud] Configuration error: {}", e);
            std::process::exit(1);
        }
    };

    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("Failed to build reqwest client");

    let sessions = SessionManager::new(config.clone(), http.clone());
    sessions.spawn_ttl_sweeper();

    let state = AppState {
        config: config.clone(),
        http,
        sessions,
        oauth_states: Arc::new(Mutex::new(HashMap::new())),
        pending_codes: Arc::new(Mutex::new(HashMap::new())),
        refresh_tokens: Arc::new(Mutex::new(HashMap::new())),
    };

    let allowed_origins = config.allowed_origins.iter()
        .map(|origin| HeaderValue::try_from(origin.as_str()).expect("validated CORS origin"))
        .collect::<Vec<_>>();
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::list(allowed_origins))
        .allow_methods([Method::GET, Method::POST, Method::OPTIONS])
        .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE])
        .max_age(Duration::from_secs(600));

    let app = Router::new()
        .route("/health", get(health))
        .route(
            "/.well-known/oauth-protected-resource",
            get(oauth_protected_resource),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(oauth_authorization_server),
        )
        .route("/oauth/authorize", get(oauth_authorize))
        .route("/oauth/callback", get(oauth_callback))
        .route("/oauth/token", post(oauth_token))
        .route("/mcp", post(mcp_endpoint))
        .layer(cors)
        .with_state(state);

    let addr = format!("0.0.0.0:{}", config.port);
    eprintln!(
        "[storm-cloud v{}] Listening on {} (public: {})",
        env!("CARGO_PKG_VERSION"),
        addr,
        config.public_base_url
    );
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .expect("Failed to bind TCP listener");
    axum::serve(listener, app).await.expect("Server error");
}

async fn health() -> impl IntoResponse {
    Json(json!({ "status": "ok", "service": "storm-cloud" }))
}

async fn oauth_protected_resource(State(state): State<AppState>) -> impl IntoResponse {
    let base = &state.config.public_base_url;
    Json(json!({
        "resource": format!("{}/mcp", base),
        "authorization_servers": [base],
        "bearer_methods_supported": ["header"]
    }))
}

async fn oauth_authorization_server(State(state): State<AppState>) -> impl IntoResponse {
    let base = &state.config.public_base_url;
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{}/oauth/authorize", base),
        "token_endpoint": format!("{}/oauth/token", base),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"]
    }))
}

async fn oauth_authorize(
    State(state): State<AppState>,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    if let Some(redirect_uri) = q.redirect_uri.as_deref() {
        if !is_redirect_uri_allowed(redirect_uri, &state.config.allowed_redirect_uris) {
            return (StatusCode::BAD_REQUEST, "redirect_uri is not registered").into_response();
        }
        if q.code_challenge_method.as_deref() != Some("S256")
            || !q.code_challenge.as_deref().is_some_and(valid_pkce_challenge)
        {
            return (StatusCode::BAD_REQUEST, "PKCE with code_challenge_method=S256 is required").into_response();
        }
    } else if q.code_challenge.is_some() || q.code_challenge_method.is_some() {
        return (StatusCode::BAD_REQUEST, "PKCE parameters require a registered redirect_uri").into_response();
    }

    let oauth_state = OAuthState {
        redirect_uri: q.redirect_uri,
        client_state: q.state,
        code_challenge: q.code_challenge,
        exp: now_unix_secs() + 600,
    };
    let state_key = match random_urlsafe_token() {
        Ok(value) => value,
        Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    };
    {
        let mut states = state.oauth_states.lock().await;
        states.retain(|_, value| value.exp > now_unix_secs());
        if states.len() >= 1024 {
            return (StatusCode::SERVICE_UNAVAILABLE, "Too many pending OAuth authorizations").into_response();
        }
        states.insert(state_key.clone(), oauth_state);
    }

    let callback = format!("{}/oauth/callback", state.config.public_base_url);
    let gh_url = format!(
        "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&state={}",
        urlencoding(&state.config.github_client_id),
        urlencoding(&callback),
        urlencoding(&state_key)
    );
    let mut response = Redirect::temporary(&gh_url).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::try_from(format!(
            "storm_oauth_state={}; HttpOnly; Secure; SameSite=Lax; Path=/oauth/callback; Max-Age=600",
            state_key
        )).expect("random OAuth state is a valid cookie value"),
    );
    response
}

async fn oauth_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(code) = q.code else {
        return (StatusCode::BAD_REQUEST, "Missing OAuth code").into_response();
    };
    let Some(returned_state) = q.state else {
        return (StatusCode::BAD_REQUEST, "Missing OAuth state").into_response();
    };
    if cookie_value(&headers, "storm_oauth_state").as_deref() != Some(returned_state.as_str()) {
        return (StatusCode::BAD_REQUEST, "OAuth state cookie mismatch").into_response();
    }
    let oauth_state = {
        let mut states = state.oauth_states.lock().await;
        states.remove(&returned_state)
    };
    let Some(oauth_state) = oauth_state.filter(|value| value.exp > now_unix_secs()) else {
        return (StatusCode::BAD_REQUEST, "OAuth state is invalid, expired, or already used").into_response();
    };

    let (user_id, login) = match exchange_github_oauth_code(&state.http, &state.config, &code).await {
        Ok(user) => user,
        Err(error) => return (StatusCode::UNAUTHORIZED, error).into_response(),
    };
    let session = UserSession {
        github_user_id: user_id,
        github_login: login.clone(),
        exp: now_unix_secs() + 3600,
    };
    let signed_token = match sign_payload(&session, &state.config.session_secret) {
        Ok(token) => token,
        Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    };

    let mut response = if let Some(redirect_uri) = oauth_state.redirect_uri {
        let authorization_code = match random_urlsafe_token() {
            Ok(value) => value,
            Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
        };
        {
            let mut codes = state.pending_codes.lock().await;
            codes.retain(|_, pending| pending.exp > now_unix_secs());
            if codes.len() >= 1024 {
                return (StatusCode::SERVICE_UNAVAILABLE, "Too many pending token exchanges").into_response();
            }
            codes.insert(authorization_code.clone(), PendingCode {
                session,
                exp: now_unix_secs() + 60,
                redirect_uri: redirect_uri.clone(),
                code_challenge: oauth_state.code_challenge,
            });
        }
        let separator = if redirect_uri.contains('?') { '&' } else { '?' };
        let mut target = format!("{}{}code={}", redirect_uri, separator, urlencoding(&authorization_code));
        if let Some(client_state) = oauth_state.client_state {
            target.push_str(&format!("&state={}", urlencoding(&client_state)));
        }
        Redirect::temporary(&target).into_response()
    } else {
        let refresh_token = match random_urlsafe_token() {
            Ok(value) => value,
            Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
        };
        {
            let mut refreshes = state.refresh_tokens.lock().await;
            refreshes.retain(|_, grant| grant.exp > now_unix_secs());
            if refreshes.len() >= 1024 {
                return (StatusCode::SERVICE_UNAVAILABLE, "Too many active refresh tokens").into_response();
            }
            refreshes.insert(refresh_token.clone(), RefreshGrant {
                github_user_id: session.github_user_id,
                github_login: session.github_login.clone(),
                exp: now_unix_secs() + 30 * 24 * 3600,
            });
        }
        let install_url = state.config.install_url();
        Html(format!(
            "<h2>StormMCP Cloud Connected ({})</h2>\\
             <p>1. Make sure you installed the GitHub App on the repositories you want to grant access to: \\
             <a href=\\\"{}\\\" target=\\\"_blank\\\">Install / Configure StormMCP GitHub App</a></p>\\
             <p>2. Access token (expires in 1 hour):</p>\\
             <pre style=\\\"word-break:break-all;background:#111;color:#0f0;padding:12px;\\\">{}</pre>\\
             <p>Refresh token (30 days, rotating):</p>\\
             <pre style=\\\"word-break:break-all;background:#111;color:#0f0;padding:12px;\\\">{}</pre>",
            login, install_url, signed_token, refresh_token
        )).into_response()
    };
    response.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_static("storm_oauth_state=; HttpOnly; Secure; SameSite=Lax; Path=/oauth/callback; Max-Age=0"),
    );
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

async fn oauth_token(
    State(state): State<AppState>,
    Form(form): Form<TokenForm>,
) -> Response {
    let now = now_unix_secs();
    let (session, refresh_token) = match form.grant_type.as_deref() {
        Some("authorization_code") => {
            let Some(code) = form.code.as_deref() else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_request", "error_description": "Missing code" }))).into_response();
            };
            let session = {
                let mut codes = state.pending_codes.lock().await;
                match consume_pending_code(
                    &mut codes,
                    code,
                    form.redirect_uri.as_deref(),
                    form.code_verifier.as_deref(),
                    now,
                ) {
                    Ok(session) => session,
                    Err(error) => {
                        return (StatusCode::BAD_REQUEST, Json(json!({
                            "error": "invalid_grant",
                            "error_description": error
                        }))).into_response();
                    }
                }
            };
            let refresh_token = match random_urlsafe_token() {
                Ok(value) => value,
                Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
            };
            {
                let mut refreshes = state.refresh_tokens.lock().await;
                refreshes.retain(|_, grant| grant.exp > now);
                if refreshes.len() >= 1024 {
                    return (StatusCode::SERVICE_UNAVAILABLE, "Too many active refresh tokens").into_response();
                }
                refreshes.insert(refresh_token.clone(), RefreshGrant {
                    github_user_id: session.github_user_id,
                    github_login: session.github_login.clone(),
                    exp: now + 30 * 24 * 3600,
                });
            }
            (session, refresh_token)
        }
        Some("refresh_token") => {
            let Some(old_refresh_token) = form.refresh_token.as_deref() else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_request", "error_description": "Missing refresh_token" }))).into_response();
            };
            let new_refresh_token = match random_urlsafe_token() {
                Ok(value) => value,
                Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
            };
            let grant = {
                let mut refreshes = state.refresh_tokens.lock().await;
                let grant = match consume_refresh_token(&mut refreshes, old_refresh_token, now) {
                    Ok(grant) => grant,
                    Err(error) => {
                        return (StatusCode::BAD_REQUEST, Json(json!({
                            "error": "invalid_grant",
                            "error_description": error
                        }))).into_response();
                    }
                };
                refreshes.retain(|_, existing| existing.exp > now);
                refreshes.insert(new_refresh_token.clone(), grant.clone());
                grant
            };
            (
                UserSession {
                    github_user_id: grant.github_user_id,
                    github_login: grant.github_login,
                    exp: now + 3600,
                },
                new_refresh_token,
            )
        }
        _ => {
            return (StatusCode::BAD_REQUEST, Json(json!({
                "error": "unsupported_grant_type"
            }))).into_response();
        }
    };

    let access_token = match sign_payload(&session, &state.config.session_secret) {
        Ok(token) => token,
        Err(error) => return (StatusCode::INTERNAL_SERVER_ERROR, error).into_response(),
    };
    let mut response = Json(json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": session.exp.saturating_sub(now_unix_secs()),
        "refresh_token": refresh_token
    })).into_response();
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

async fn mcp_endpoint(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<Value>,
) -> Response {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(str::trim);

    let Some(token) = bearer else {
        return unauthorized_response(&state.config);
    };
    let session = match verify_user_session(token, &state.config.session_secret) {
        Ok(s) => s,
        Err(_) => return unauthorized_response(&state.config),
    };

    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

    let body = match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "storm-cloud",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        }),
        "notifications/initialized" => {
            return StatusCode::ACCEPTED.into_response();
        }
        "tools/list" => match state.sessions.list_all_tools().await {
            Ok(tools) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tools }
            }),
            Err(e) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": e }
            }),
        },
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let res = state.sessions.call_tool(&session, name, &args).await;
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": res
            })
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {}", method) }
        }),
    };

    Json(body).into_response()
}

fn consume_refresh_token(
    tokens: &mut HashMap<String, RefreshGrant>,
    token: &str,
    now: u64,
) -> Result<RefreshGrant, String> {
    let Some(grant) = tokens.get(token) else {
        return Err("Refresh token is invalid or already used".to_string());
    };
    if grant.exp <= now {
        tokens.remove(token);
        return Err("Refresh token expired".to_string());
    }
    tokens.remove(token)
        .ok_or_else(|| "Refresh token is invalid or already used".to_string())
}

fn consume_pending_code(
    codes: &mut HashMap<String, PendingCode>,
    code: &str,
    redirect_uri: Option<&str>,
    verifier: Option<&str>,
    now: u64,
) -> Result<UserSession, String> {
    let Some(pending) = codes.get(code) else {
        return Err("Authorization code is invalid or already used".to_string());
    };
    if pending.exp <= now {
        codes.remove(code);
        return Err("Authorization code expired".to_string());
    }
    if redirect_uri != Some(pending.redirect_uri.as_str()) {
        return Err("redirect_uri does not match the authorization request".to_string());
    }
    if let Some(expected_challenge) = pending.code_challenge.as_deref() {
        let Some(verifier) = verifier.filter(|value| valid_pkce_verifier(value)) else {
            return Err("A valid PKCE code_verifier is required".to_string());
        };
        if pkce_s256(verifier) != expected_challenge {
            return Err("PKCE verification failed".to_string());
        }
    }
    codes.remove(code)
        .map(|pending| pending.session)
        .ok_or_else(|| "Authorization code is invalid or already used".to_string())
}

fn random_urlsafe_token() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|error| format!("Secure random generation failed: {}", error))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn valid_pkce_challenge(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn valid_pkce_verifier(value: &str) -> bool {
    (43..=128).contains(&value.len())
        && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
}

fn pkce_s256(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(header::COOKIE)?.to_str().ok()?.split(';').find_map(|part| {
        let (key, value) = part.trim().split_once('=')?;
        (key == name).then(|| value.to_string())
    })
}

fn unauthorized_response(config: &CloudConfig) -> Response {
    let www = format!(
        "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\"",
        config.public_base_url
    );
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, www)],
        Json(json!({
            "error": "unauthorized",
            "authorizeUrl": format!("{}/oauth/authorize", config.public_base_url),
            "installAppUrl": config.install_url()
        })),
    )
        .into_response()
}

fn urlencoding(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

#[cfg(test)]
mod security_tests {
    use super::*;

    #[test]
    fn pkce_s256_matches_rfc_7636_vector() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(pkce_s256(verifier), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert!(valid_pkce_verifier(verifier));
        assert!(!valid_pkce_verifier("short"));
        assert!(valid_pkce_challenge("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"));
    }

    #[test]
    fn authorization_codes_are_expiring_single_use_and_pkce_bound() {
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let session = UserSession {
            github_user_id: 42,
            github_login: "tester".to_string(),
            exp: 10_000,
        };
        let mut codes = HashMap::new();
        codes.insert("one-time".to_string(), PendingCode {
            session: session.clone(),
            exp: 500,
            redirect_uri: "https://client.example/callback".to_string(),
            code_challenge: Some(pkce_s256(verifier)),
        });

        assert!(consume_pending_code(&mut codes, "one-time", Some("https://attacker.example/callback"), Some(verifier), 100).is_err());
        assert!(codes.contains_key("one-time"), "redirect mismatch must not consume the code");
        assert!(consume_pending_code(&mut codes, "one-time", Some("https://client.example/callback"), None, 100).is_err());
        assert!(codes.contains_key("one-time"), "failed PKCE must not consume the code");
        assert!(consume_pending_code(&mut codes, "one-time", Some("https://client.example/callback"), Some("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjY"), 100).is_err());
        assert!(codes.contains_key("one-time"));
        assert_eq!(consume_pending_code(&mut codes, "one-time", Some("https://client.example/callback"), Some(verifier), 100).unwrap(), session);
        assert!(consume_pending_code(&mut codes, "one-time", Some("https://client.example/callback"), Some(verifier), 100).is_err());

        codes.insert("expired".to_string(), PendingCode {
            session,
            exp: 99,
            redirect_uri: "https://client.example/callback".to_string(),
            code_challenge: None,
        });
        assert!(consume_pending_code(&mut codes, "expired", Some("https://client.example/callback"), None, 100).is_err());
        assert!(!codes.contains_key("expired"));
    }

    #[test]
    fn refresh_tokens_rotate_once_and_expire() {
        let grant = RefreshGrant {
            github_user_id: 42,
            github_login: "tester".to_string(),
            exp: 500,
        };
        let mut tokens = HashMap::new();
        tokens.insert("refresh-one".to_string(), grant.clone());

        assert_eq!(consume_refresh_token(&mut tokens, "refresh-one", 100).unwrap().github_user_id, 42);
        assert!(consume_refresh_token(&mut tokens, "refresh-one", 100).is_err());

        tokens.insert("expired-refresh".to_string(), RefreshGrant {
            exp: 99,
            ..grant
        });
        assert!(consume_refresh_token(&mut tokens, "expired-refresh", 100).is_err());
        assert!(!tokens.contains_key("expired-refresh"));
    }

    #[test]
    fn random_oauth_values_are_url_safe_and_distinct() {
        let first = random_urlsafe_token().unwrap();
        let second = random_urlsafe_token().unwrap();
        assert_eq!(first.len(), 43);
        assert_ne!(first, second);
        assert!(first.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'));
    }

    #[test]
    fn cookie_parser_matches_exact_cookie_name() {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_static("a=1; storm_oauth_state=opaque-state; b=2"));
        assert_eq!(cookie_value(&headers, "storm_oauth_state").as_deref(), Some("opaque-state"));
        assert_eq!(cookie_value(&headers, "state").as_deref(), None);
    }
}
