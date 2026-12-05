mod auth;
mod bridge;
mod config;

use auth::{
    exchange_github_oauth_code, now_unix_secs, sign_payload, verify_payload, verify_user_session,
    OAuthState, UserSession,
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, post},
    Form, Json, Router,
};
use bridge::SessionManager;
use config::CloudConfig;
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;
use tower_http::cors::CorsLayer;

#[derive(Clone)]
struct AppState {
    config: Arc<CloudConfig>,
    http: reqwest::Client,
    sessions: SessionManager,
}

#[derive(Deserialize)]
struct AuthorizeQuery {
    redirect_uri: Option<String>,
    state: Option<String>,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

#[derive(Deserialize)]
struct TokenForm {
    code: String,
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
    };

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
        .layer(CorsLayer::permissive())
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
        "grant_types_supported": ["authorization_code"],
        "token_endpoint_auth_methods_supported": ["none"]
    }))
}

async fn oauth_authorize(
    State(state): State<AppState>,
    Query(q): Query<AuthorizeQuery>,
) -> Response {
    let oauth_state = OAuthState {
        redirect_uri: q.redirect_uri,
        client_state: q.state,
        exp: now_unix_secs() + 600,
    };
    let signed_state = match sign_payload(&oauth_state, &state.config.session_secret) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };
    let callback = format!("{}/oauth/callback", state.config.public_base_url);
    let gh_url = format!(
        "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&state={}",
        urlencoding(&state.config.github_client_id),
        urlencoding(&callback),
        urlencoding(&signed_state)
    );
    Redirect::temporary(&gh_url).into_response()
}

async fn oauth_callback(
    State(state): State<AppState>,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(code) = q.code else {
        return (StatusCode::BAD_REQUEST, "Missing OAuth code").into_response();
    };
    let (user_id, login) = match exchange_github_oauth_code(&state.http, &state.config, &code).await
    {
        Ok(u) => u,
        Err(e) => return (StatusCode::UNAUTHORIZED, e).into_response(),
    };

    // Issue a 30-day stateless signed session token (repo permissions are still verified live on every call).
    let session = UserSession {
        github_user_id: user_id,
        github_login: login.clone(),
        exp: now_unix_secs() + 30 * 24 * 3600,
    };
    let signed_token = match sign_payload(&session, &state.config.session_secret) {
        Ok(t) => t,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    };

    if let Some(raw_state) = q.state {
        if let Ok(st) = verify_payload::<OAuthState>(&raw_state, &state.config.session_secret) {
            if st.exp > now_unix_secs() {
                if let Some(redir) = st.redirect_uri {
                    let sep = if redir.contains('?') { '&' } else { '?' };
                    let mut target = format!(
                        "{}{}code={}",
                        redir,
                        sep,
                        urlencoding(&signed_token)
                    );
                    if let Some(cs) = st.client_state {
                        target.push_str(&format!("&state={}", urlencoding(&cs)));
                    }
                    return Redirect::temporary(&target).into_response();
                }
            }
        }
    }

    let install_url = state.config.install_url();
    Html(format!(
        "<h2>StormMCP Cloud Connected ({})</h2>\
         <p>1. Make sure you installed the GitHub App on the repositories you want to grant access to: \
         <a href=\"{}\" target=\"_blank\">Install / Configure StormMCP GitHub App</a></p>\
         <p>2. If your MCP client asks for a Bearer token manually, copy this token:</p>\
         <pre style=\"word-break:break-all;background:#111;color:#0f0;padding:12px;\">{}</pre>",
        login, install_url, signed_token
    ))
    .into_response()
}

async fn oauth_token(
    State(state): State<AppState>,
    Form(form): Form<TokenForm>,
) -> Response {
    match verify_user_session(&form.code, &state.config.session_secret) {
        Ok(_) => Json(json!({
            "access_token": form.code,
            "token_type": "Bearer",
            "expires_in": 30 * 24 * 3600
        }))
        .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid_grant", "error_description": e }))).into_response(),
    }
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
