use crate::config::CloudConfig;
use base64::Engine;
use hmac::{Hmac, Mac};
use jsonwebtoken::{encode, Algorithm, EncodingKey, Header};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserSession {
    pub github_user_id: u64,
    pub github_login: String,
    pub exp: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthState {
    pub redirect_uri: Option<String>,
    pub client_state: Option<String>,
    pub code_challenge: Option<String>,
    pub exp: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepoAccessLevel {
    Pull,
    Push,
}

#[derive(Debug, Clone)]
pub struct ScopedRepoToken {
    pub installation_id: u64,
    pub token: String,
    pub default_branch: String,
}

#[derive(Serialize)]
struct AppJwtClaims {
    iat: u64,
    exp: u64,
    iss: String,
}

pub fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn sign_payload<T: Serialize>(payload: &T, secret: &[u8]) -> Result<String, String> {
    let json_bytes = serde_json::to_vec(payload).map_err(|e| e.to_string())?;
    let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&json_bytes);
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|e| e.to_string())?;
    mac.update(b64.as_bytes());
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
    Ok(format!("{}.{}", b64, sig))
}

pub fn verify_payload<T: for<'de> Deserialize<'de>>(
    token: &str,
    secret: &[u8],
) -> Result<T, String> {
    let Some((b64, sig_b64)) = token.split_once('.') else {
        return Err("Malformed token".to_string());
    };
    let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(sig_b64)
        .map_err(|_| "Invalid token signature encoding".to_string())?;
    let mut mac = HmacSha256::new_from_slice(secret).map_err(|e| e.to_string())?;
    mac.update(b64.as_bytes());
    mac.verify_slice(&sig)
        .map_err(|_| "Invalid token signature".to_string())?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(b64)
        .map_err(|_| "Invalid token payload encoding".to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| format!("Invalid token JSON: {}", e))
}

pub fn verify_user_session(token: &str, secret: &[u8]) -> Result<UserSession, String> {
    let session: UserSession = verify_payload(token, secret)?;
    if session.exp <= now_unix_secs() {
        return Err("Session token expired; re-authenticate via /oauth/authorize".to_string());
    }
    Ok(session)
}

pub fn mint_app_jwt(config: &CloudConfig) -> Result<String, String> {
    let now = now_unix_secs();
    let claims = AppJwtClaims {
        iat: now.saturating_sub(60),
        exp: now + 540,
        iss: config.github_app_id.clone(),
    };
    let key = EncodingKey::from_rsa_pem(config.github_private_key_pem.as_bytes())
        .map_err(|e| format!("Failed to load GitHub App RSA private key: {}", e))?;
    encode(&Header::new(Algorithm::RS256), &claims, &key)
        .map_err(|e| format!("Failed to sign GitHub App JWT: {}", e))
}

/// Exchanges a GitHub OAuth code for the authenticated GitHub user's `(id, login)`.
pub async fn exchange_github_oauth_code(
    http: &reqwest::Client,
    config: &CloudConfig,
    code: &str,
) -> Result<(u64, String), String> {
    #[derive(Deserialize)]
    struct TokenResp {
        access_token: Option<String>,
        error_description: Option<String>,
    }
    #[derive(Deserialize)]
    struct GhUser {
        id: u64,
        login: String,
    }

    let token_resp: TokenResp = http
        .post("https://github.com/login/oauth/access_token")
        .header("Accept", "application/json")
        .header("User-Agent", "StormMCP-Cloud")
        .form(&[
            ("client_id", config.github_client_id.as_str()),
            ("client_secret", config.github_client_secret.as_str()),
            ("code", code),
        ])
        .send()
        .await
        .map_err(|e| format!("GitHub OAuth token request failed: {}", e))?
        .json()
        .await
        .map_err(|e| format!("Failed to parse GitHub OAuth token response: {}", e))?;

    let user_token = token_resp.access_token.ok_or_else(|| {
        token_resp
            .error_description
            .unwrap_or_else(|| "GitHub OAuth did not return an access_token".to_string())
    })?;

    let user: GhUser = http
        .get("https://api.github.com/user")
        .header("Authorization", format!("Bearer {}", user_token))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "StormMCP-Cloud")
        .send()
        .await
        .map_err(|e| format!("GitHub /user lookup failed: {}", e))?
        .error_for_status()
        .map_err(|e| format!("GitHub /user returned error: {}", e))?
        .json()
        .await
        .map_err(|e| format!("Failed to parse GitHub /user JSON: {}", e))?;

    Ok((user.id, user.login))
}

/// Multi-tenant authorization gate:
/// 1. Looks up the GitHub App installation for `owner/repo`.
/// 2. Mints an installation token scoped ONLY to `repo`.
/// 3. Verifies that `session.github_login` has `pull` or `push` collaborator permission on `owner/repo`.
pub async fn authorize_user_repo(
    http: &reqwest::Client,
    config: &CloudConfig,
    session: &UserSession,
    owner: &str,
    repo: &str,
    required: RepoAccessLevel,
) -> Result<ScopedRepoToken, String> {
    let app_jwt = mint_app_jwt(config)?;

    #[derive(Deserialize)]
    struct InstallationResp {
        id: u64,
    }
    let inst_url = format!("https://api.github.com/repos/{}/{}/installation", owner, repo);
    let inst_res = http
        .get(&inst_url)
        .header("Authorization", format!("Bearer {}", app_jwt))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "StormMCP-Cloud")
        .send()
        .await
        .map_err(|e| format!("GitHub installation lookup failed: {}", e))?;

    if inst_res.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!(
            "StormMCP GitHub App is not installed on '{}/{}'. Install and grant access here: {}",
            owner,
            repo,
            config.install_url()
        ));
    }
    let inst: InstallationResp = inst_res
        .error_for_status()
        .map_err(|e| format!("GitHub installation lookup error: {}", e))?
        .json()
        .await
        .map_err(|e| format!("Invalid installation JSON: {}", e))?;

    // Mint an installation access token scoped strictly to this single repository.
    #[derive(Deserialize)]
    struct InstTokenResp {
        token: String,
    }
    let tok_url = format!(
        "https://api.github.com/app/installations/{}/access_tokens",
        inst.id
    );
    let tok_resp: InstTokenResp = http
        .post(&tok_url)
        .header("Authorization", format!("Bearer {}", app_jwt))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "StormMCP-Cloud")
        .json(&serde_json::json!({ "repositories": [repo] }))
        .send()
        .await
        .map_err(|e| format!("Failed to mint installation token: {}", e))?
        .error_for_status()
        .map_err(|e| format!("GitHub installation token error: {}", e))?
        .json()
        .await
        .map_err(|e| format!("Invalid installation token JSON: {}", e))?;

    // CRITICAL MULTI-TENANT CHECK: Verify this specific GitHub user has permission on owner/repo.
    #[derive(Deserialize)]
    struct PermResp {
        permission: String,
    }
    let perm_url = format!(
        "https://api.github.com/repos/{}/{}/collaborators/{}/permission",
        owner, repo, session.github_login
    );
    let perm_res = http
        .get(&perm_url)
        .header("Authorization", format!("Bearer {}", tok_resp.token))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "StormMCP-Cloud")
        .send()
        .await
        .map_err(|e| format!("Failed to verify user repository permission: {}", e))?;

    if !perm_res.status().is_success() {
        return Err(format!(
            "Access denied: GitHub user '{}' does not have collaborator access to '{}/{}'.",
            session.github_login, owner, repo
        ));
    }
    let perm: PermResp = perm_res
        .json()
        .await
        .map_err(|e| format!("Invalid collaborator permission JSON: {}", e))?;

    let allowed = match required {
        RepoAccessLevel::Pull => matches!(perm.permission.as_str(), "admin" | "write" | "read"),
        RepoAccessLevel::Push => matches!(perm.permission.as_str(), "admin" | "write"),
    };
    if !allowed {
        return Err(format!(
            "Access denied: user '{}' has '{}' permission on '{}/{}', which is insufficient.",
            session.github_login, perm.permission, owner, repo
        ));
    }

    #[derive(Deserialize)]
    struct RepoMeta {
        default_branch: Option<String>,
    }
    let mut default_branch = "main".to_string();
    if let Ok(resp) = http
        .get(format!("https://api.github.com/repos/{}/{}", owner, repo))
        .header("Authorization", format!("Bearer {}", tok_resp.token))
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", "StormMCP-Cloud")
        .send()
        .await
    {
        if resp.status().is_success() {
            if let Ok(meta) = resp.json::<RepoMeta>().await {
                if let Some(b) = meta.default_branch {
                    default_branch = b;
                }
            }
        }
    }

    Ok(ScopedRepoToken {
        installation_id: inst.id,
        token: tok_resp.token,
        default_branch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_session_roundtrip_rejects_tampering_and_expiry() {
        let secret = b"super-secret-key-for-storm-cloud-tests";
        let session = UserSession {
            github_user_id: 42,
            github_login: "m4ohamed".to_string(),
            exp: now_unix_secs() + 3600,
        };
        let token = sign_payload(&session, secret).unwrap();
        let parsed = verify_user_session(&token, secret).unwrap();
        assert_eq!(parsed, session);

        // Tamper with signature
        let tampered = format!("{}X", token);
        assert!(verify_user_session(&tampered, secret).is_err());

        // Expired token must fail
        let expired = UserSession {
            github_user_id: 42,
            github_login: "m4ohamed".to_string(),
            exp: now_unix_secs().saturating_sub(10),
        };
        let exp_token = sign_payload(&expired, secret).unwrap();
        assert!(verify_user_session(&exp_token, secret).is_err());
    }
}
