use base64::Engine;
use std::env;
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub struct CloudConfig {
    pub port: u16,
    pub public_base_url: String,
    pub github_app_id: String,
    pub github_app_slug: String,
    pub github_client_id: String,
    pub github_client_secret: String,
    pub github_private_key_pem: String,
    pub session_secret: Vec<u8>,
    pub storm_mcp_bin: PathBuf,
    pub workspace_base_dir: PathBuf,
    pub max_active_sessions: usize,
    pub session_ttl_secs: u64,
}

impl CloudConfig {
    pub fn from_env() -> Result<Self, String> {
        let port = env::var("PORT")
            .ok()
            .and_then(|v| v.parse::<u16>().ok())
            .unwrap_or(8080);

        let public_base_url = required_env("PUBLIC_BASE_URL")?
            .trim_end_matches('/')
            .to_string();
        let github_app_id = required_env("GITHUB_APP_ID")?;
        let github_app_slug = required_env("GITHUB_APP_SLUG")?;
        let github_client_id = required_env("GITHUB_CLIENT_ID")?;
        let github_client_secret = required_env("GITHUB_CLIENT_SECRET")?;
        let raw_pem = required_env("GITHUB_APP_PRIVATE_KEY")?;
        let github_private_key_pem = normalize_pem(&raw_pem)?;
        let session_secret = required_env("SESSION_SECRET")?.into_bytes();
        if session_secret.len() < 16 {
            return Err("SESSION_SECRET must be at least 16 bytes long".to_string());
        }

        let storm_mcp_bin = env::var("STORM_MCP_BIN")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/storm-mcp"));
        let workspace_base_dir = env::var("WORKSPACE_BASE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/tmp/storm-cloud"));
        let max_active_sessions = env::var("MAX_ACTIVE_SESSIONS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(4)
            .clamp(1, 32);
        let session_ttl_secs = env::var("SESSION_TTL_SECS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(900)
            .clamp(60, 7200);

        Ok(Self {
            port,
            public_base_url,
            github_app_id,
            github_app_slug,
            github_client_id,
            github_client_secret,
            github_private_key_pem,
            session_secret,
            storm_mcp_bin,
            workspace_base_dir,
            max_active_sessions,
            session_ttl_secs,
        })
    }

    pub fn install_url(&self) -> String {
        format!(
            "https://github.com/apps/{}/installations/new",
            self.github_app_slug
        )
    }
}

fn required_env(name: &str) -> Result<String, String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("Missing required environment variable: {}", name))
}

/// Accepts raw PEM, Render `\n`-escaped PEM, or base64-encoded PEM.
pub fn normalize_pem(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.contains("BEGIN") && trimmed.contains("PRIVATE KEY") {
        return Ok(trimmed.replace("\\n", "\n"));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .map_err(|e| format!("Invalid GITHUB_APP_PRIVATE_KEY (not raw PEM or valid base64): {}", e))?;
    let pem = String::from_utf8(decoded)
        .map_err(|e| format!("Decoded GITHUB_APP_PRIVATE_KEY is not UTF-8: {}", e))?;
    if !pem.contains("BEGIN") || !pem.contains("PRIVATE KEY") {
        return Err("GITHUB_APP_PRIVATE_KEY does not contain a valid PEM private key header".to_string());
    }
    Ok(pem)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_pem_handles_escaped_newlines_and_base64() {
        let escaped = "-----BEGIN RSA PRIVATE KEY-----\\nABC\\n-----END RSA PRIVATE KEY-----";
        let norm = normalize_pem(escaped).unwrap();
        assert!(norm.contains('\n'));
        assert!(!norm.contains("\\n"));

        let b64 = base64::engine::general_purpose::STANDARD.encode(&norm);
        let from_b64 = normalize_pem(&b64).unwrap();
        assert_eq!(from_b64, norm);
    }
}
