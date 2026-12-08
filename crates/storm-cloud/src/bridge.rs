use crate::auth::{authorize_user_repo, RepoAccessLevel, UserSession};
use crate::config::CloudConfig;
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

pub struct UserWorkspace {
    pub owner: String,
    pub repo: String,
    pub branch: String,
    pub dir: PathBuf,
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: BufReader<ChildStdout>,
    pub next_req_id: u64,
    pub last_used: Instant,
}

#[derive(Clone)]
pub struct SessionManager {
    config: Arc<CloudConfig>,
    http: reqwest::Client,
    sessions: Arc<Mutex<HashMap<u64, Arc<Mutex<UserWorkspace>>>>>,
    // Serialize workspace creation/eviction so the global session cap and per-user
    // workspace directory remain consistent across concurrent repo_open calls.
    workspace_lifecycle: Arc<Mutex<()>>,
    cached_core_tools: Arc<Mutex<Option<Vec<Value>>>>,
}

impl SessionManager {
    pub fn new(config: Arc<CloudConfig>, http: reqwest::Client) -> Self {
        Self {
            config,
            http,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            workspace_lifecycle: Arc::new(Mutex::new(())),
            cached_core_tools: Arc::new(Mutex::new(None)),
        }
    }

    pub fn spawn_ttl_sweeper(&self) {
        let mgr = self.clone();
        tokio::spawn(async move {
            let ttl = Duration::from_secs(mgr.config.session_ttl_secs);
            loop {
                tokio::time::sleep(Duration::from_secs(60)).await;
                let snapshot: Vec<(u64, Arc<Mutex<UserWorkspace>>)> = {
                    let guard = mgr.sessions.lock().await;
                    guard.iter().map(|(uid, ws)| (*uid, ws.clone())).collect()
                };
                for (uid, workspace) in snapshot {
                    let expired = {
                        let mut ws = workspace.lock().await;
                        if ws.last_used.elapsed() > ttl {
                            let _ = ws.child.kill().await;
                            let _ = std::fs::remove_dir_all(&ws.dir);
                            true
                        } else {
                            false
                        }
                    };
                    if expired {
                        let mut guard = mgr.sessions.lock().await;
                        if guard
                            .get(&uid)
                            .is_some_and(|current| Arc::ptr_eq(current, &workspace))
                        {
                            guard.remove(&uid);
                        }
                    }
                }
            }
        });
    }

    pub fn cloud_tool_definitions() -> Vec<Value> {
        vec![
            json!({
                "name": "storm_repo_open",
                "description": "Clone or sync one of YOUR authorized GitHub repositories into an isolated workspace and bind StormMCP to it.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "owner": { "type": "string", "description": "GitHub repository owner (user or org)" },
                        "repo": { "type": "string", "description": "GitHub repository name" },
                        "branch": { "type": "string", "description": "Optional branch name (defaults to repository default branch)" }
                    },
                    "required": ["owner", "repo"]
                }
            }),
            json!({
                "name": "storm_repo_push",
                "description": "Stage only explicitly selected workspace-relative paths, commit, and push them to GitHub.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "message": { "type": "string", "description": "Git commit message" },
                        "branch": { "type": "string", "description": "Target branch to push (defaults to opened branch)" },
                        "paths": { "type": "array", "minItems": 1, "maxItems": 100, "items": { "type": "string" }, "description": "Explicit workspace-relative files/directories to stage when the tree is dirty; omit to retry a previous failed push on a clean tree." }
                    },
                    "required": ["message"]
                }
            }),
            json!({
                "name": "storm_repo_create_pr",
                "description": "Open a Pull Request on your currently opened GitHub repository.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string", "description": "Pull request title" },
                        "body": { "type": "string", "description": "Pull request description" },
                        "head": { "type": "string", "description": "Source branch containing your pushed commits" },
                        "base": { "type": "string", "description": "Target base branch (defaults to repository default branch)" }
                    },
                    "required": ["title", "head"]
                }
            }),
        ]
    }

    pub async fn list_all_tools(&self) -> Result<Vec<Value>, String> {
        let mut all = Self::cloud_tool_definitions();
        let mut cache = self.cached_core_tools.lock().await;
        if cache.is_none() {
            let core = self.probe_core_tools().await?;
            *cache = Some(core);
        }
        if let Some(ref core) = *cache {
            all.extend(core.iter().cloned());
        }
        Ok(all)
    }

    async fn probe_core_tools(&self) -> Result<Vec<Value>, String> {
        let probe_dir = self.config.workspace_base_dir.join("_probe");
        let _ = std::fs::create_dir_all(&probe_dir);
        let (mut child, mut stdin, mut stdout) =
            spawn_storm_mcp(&self.config.storm_mcp_bin, &probe_dir).await?;
        let _ = rpc_call(
            &mut stdin,
            &mut stdout,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "storm-cloud", "version": env!("CARGO_PKG_VERSION") }
            }),
        )
        .await?;
        let resp = rpc_call(&mut stdin, &mut stdout, 2, "tools/list", json!({})).await?;
        let _ = child.kill().await;
        let tools = resp
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(tools)
    }

    pub async fn call_tool(&self, session: &UserSession, tool_name: &str, args: &Value) -> Value {
        match tool_name {
            "storm_repo_open" => match self.handle_repo_open(session, args).await {
                Ok(v) => ok_tool_json(&v),
                Err(e) => err_tool_text(e),
            },
            "storm_repo_push" => match self.handle_repo_push(session, args).await {
                Ok(v) => ok_tool_json(&v),
                Err(e) => err_tool_text(e),
            },
            "storm_repo_create_pr" => match self.handle_repo_create_pr(session, args).await {
                Ok(v) => ok_tool_json(&v),
                Err(e) => err_tool_text(e),
            },
            "storm_set_workspace" => err_tool_text(
                "storm_set_workspace is disabled in StormMCP Cloud; use storm_repo_open(owner, repo, branch?) instead.",
            ),
            other => match self.forward_to_storm_mcp(session, other, args).await {
                Ok(v) => v,
                Err(e) => err_tool_text(e),
            },
        }
    }

    async fn handle_repo_open(&self, session: &UserSession, args: &Value) -> Result<Value, String> {
        // Keep the full lifecycle (replacement, capacity check, clone, spawn, insert)
        // atomic with respect to other opens. Do not hold the sessions-map lock over I/O.
        let _lifecycle = self.workspace_lifecycle.lock().await;
        let owner = args
            .get("owner")
            .and_then(|v| v.as_str())
            .ok_or("Missing required argument: owner")?;
        let repo = args
            .get("repo")
            .and_then(|v| v.as_str())
            .ok_or("Missing required argument: repo")?;
        validate_github_ident(owner, "owner")?;
        validate_github_ident(repo, "repo")?;

        let scoped = authorize_user_repo(
            &self.http,
            &self.config,
            session,
            owner,
            repo,
            RepoAccessLevel::Pull,
        )
        .await?;

        let branch = args
            .get("branch")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| scoped.default_branch.clone());
        validate_git_ref(&branch)?;

        let ws_dir = isolated_workspace_dir(
            &self.config.workspace_base_dir,
            session.github_user_id,
            owner,
            repo,
        );

        // Remove the previous workspace under the map lock, then perform async cleanup
        // after releasing it so unrelated users are never blocked by process shutdown.
        let previous = self.sessions.lock().await.remove(&session.github_user_id);
        if let Some(previous) = previous {
            let mut ws = previous.lock().await;
            let _ = ws.child.kill().await;
            let _ = std::fs::remove_dir_all(&ws.dir);
        }

        // Enforce the active-session cap without holding the global map lock while awaiting.
        let snapshot: Vec<(u64, Arc<Mutex<UserWorkspace>>)> = {
            let guard = self.sessions.lock().await;
            guard.iter().map(|(uid, ws)| (*uid, ws.clone())).collect()
        };
        let mut oldest: Option<(u64, Instant, Arc<Mutex<UserWorkspace>>)> = None;
        for (uid, workspace) in snapshot {
            let last_used = workspace.lock().await.last_used;
            if oldest
                .as_ref()
                .map_or(true, |(_, seen, _)| last_used < *seen)
            {
                oldest = Some((uid, last_used, workspace));
            }
        }
        if self.sessions.lock().await.len() >= self.config.max_active_sessions {
            if let Some((oldest_uid, _, oldest_workspace)) = oldest {
                {
                    let mut guard = oldest_workspace.lock().await;
                    let _ = guard.child.kill().await;
                    let _ = std::fs::remove_dir_all(&guard.dir);
                }
                let mut guard = self.sessions.lock().await;
                if guard
                    .get(&oldest_uid)
                    .is_some_and(|current| Arc::ptr_eq(current, &oldest_workspace))
                {
                    guard.remove(&oldest_uid);
                }
            }
        }

        if ws_dir.exists() {
            let _ = std::fs::remove_dir_all(&ws_dir);
        }
        std::fs::create_dir_all(&ws_dir)
            .map_err(|e| format!("Failed to create isolated workspace dir: {}", e))?;

        // Keep credentials out of both the clone URL and .git/config. Git receives
        // the short-lived installation token through process-scoped config only.
        let clean_url = format!("https://github.com/{}/{}.git", owner, repo);
        if let Err(error) = run_git_with_token(
            &[
                "clone", "--depth", "1", "--branch", &branch, &clean_url, ".",
            ],
            &ws_dir,
            &scoped.token,
        )
        .await
        {
            let _ = std::fs::remove_dir_all(&ws_dir);
            return Err(error);
        }
        let _ = run_git(&["config", "user.name", &session.github_login], &ws_dir).await;
        let noreply = format!(
            "{}+{}@users.noreply.github.com",
            session.github_user_id, session.github_login
        );
        let _ = run_git(&["config", "user.email", &noreply], &ws_dir).await;

        let (child, mut stdin, mut stdout) =
            spawn_storm_mcp(&self.config.storm_mcp_bin, &ws_dir).await?;
        let _ = rpc_call(
            &mut stdin,
            &mut stdout,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "storm-cloud", "version": env!("CARGO_PKG_VERSION") }
            }),
        )
        .await?;

        let ws = UserWorkspace {
            owner: owner.to_string(),
            repo: repo.to_string(),
            branch: branch.clone(),
            dir: ws_dir,
            child,
            stdin,
            stdout,
            next_req_id: 2,
            last_used: Instant::now(),
        };
        self.sessions
            .lock()
            .await
            .insert(session.github_user_id, Arc::new(Mutex::new(ws)));

        Ok(json!({
            "opened": true,
            "owner": owner,
            "repo": repo,
            "branch": branch,
            "installationId": scoped.installation_id,
            "authenticatedAs": session.github_login
        }))
    }

    async fn handle_repo_push(&self, session: &UserSession, args: &Value) -> Result<Value, String> {
        let message = args
            .get("message")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing required argument: message")?;

        let workspace = self
            .sessions
            .lock()
            .await
            .get(&session.github_user_id)
            .cloned()
            .ok_or("No open repository. Call storm_repo_open(owner, repo) first.")?;
        let mut ws_guard = workspace.lock().await;
        ws_guard.last_used = Instant::now();
        let (owner, repo, default_branch, ws_dir) = (
            ws_guard.owner.clone(),
            ws_guard.repo.clone(),
            ws_guard.branch.clone(),
            ws_guard.dir.clone(),
        );

        let target_branch = args
            .get("branch")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_branch)
            .to_string();
        validate_git_ref(&target_branch)?;

        let scoped = authorize_user_repo(
            &self.http,
            &self.config,
            session,
            &owner,
            &repo,
            RepoAccessLevel::Push,
        )
        .await?;

        let status = run_git(&["status", "--porcelain"], &ws_dir).await?;
        let has_working_changes = !status.trim().is_empty();

        if target_branch != default_branch {
            run_git(&["checkout", "-B", &target_branch], &ws_dir).await?;
        }

        if has_working_changes {
            let paths = args.get("paths").and_then(Value::as_array)
                .ok_or("Missing required argument: paths (explicit paths are required; implicit staging is disabled)")?;
            if paths.is_empty() || paths.len() > 100 {
                return Err("paths must contain between 1 and 100 explicit entries".to_string());
            }
            let mut validated_paths = Vec::with_capacity(paths.len());
            for value in paths {
                let path = value
                    .as_str()
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .ok_or("Every paths entry must be a non-empty string")?;
                let candidate = Path::new(path);
                if candidate.is_absolute()
                    || path.contains(':')
                    || candidate.components().any(|component| matches!(component, std::path::Component::ParentDir))
                    || candidate.components().any(|component| matches!(component, std::path::Component::Normal(name) if name.to_string_lossy().eq_ignore_ascii_case(".git")))
                {
                    return Err(format!("Refusing unsafe repository path '{}'", path));
                }
                let normalized = normalize_selected_path(path)?;
                validated_paths.push(normalized);
            }

            let staged_before =
                run_git(&["diff", "--cached", "--name-only", "-z"], &ws_dir).await?;
            for staged_path in staged_before.split('\0').filter(|path| !path.is_empty()) {
                let covered = validated_paths
                    .iter()
                    .any(|selected| selected_path_covers(selected, staged_path));
                if !covered {
                    return Err(format!("Refusing to commit pre-staged path '{}' outside the explicit paths selection", staged_path));
                }
            }
            let mut add_args: Vec<&str> = vec!["--literal-pathspecs", "add", "--"];
            add_args.extend(validated_paths.iter().map(String::as_str));
            run_git(&add_args, &ws_dir).await?;
            run_git(&["commit", "-m", message], &ws_dir).await?;
        }

        // Push is attempted even for a clean tree so a previous push failure can be retried
        // without creating another commit.
        let sha = run_git(&["rev-parse", "HEAD"], &ws_dir).await?;
        let push_url = format!("https://github.com/{}/{}.git", owner, repo);
        let refspec = format!("HEAD:refs/heads/{}", target_branch);
        run_git_with_token(&["push", &push_url, &refspec], &ws_dir, &scoped.token).await?;

        Ok(json!({
            "pushed": true,
            "committed": has_working_changes,
            "owner": owner,
            "repo": repo,
            "branch": target_branch,
            "commitSha": sha.trim(),
            "commitUrl": format!("https://github.com/{}/{}/commit/{}", owner, repo, sha.trim())
        }))
    }

    async fn handle_repo_create_pr(
        &self,
        session: &UserSession,
        args: &Value,
    ) -> Result<Value, String> {
        let title = args
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing required argument: title")?;
        let head = args
            .get("head")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("Missing required argument: head")?;
        validate_git_ref(head)?;

        let workspace = self
            .sessions
            .lock()
            .await
            .get(&session.github_user_id)
            .cloned()
            .ok_or("No open repository. Call storm_repo_open(owner, repo) first.")?;
        let (owner, repo, default_branch) = {
            let mut ws = workspace.lock().await;
            ws.last_used = Instant::now();
            (ws.owner.clone(), ws.repo.clone(), ws.branch.clone())
        };
        let base = args
            .get("base")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_branch);
        validate_git_ref(base)?;
        let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("");

        let scoped = authorize_user_repo(
            &self.http,
            &self.config,
            session,
            &owner,
            &repo,
            RepoAccessLevel::Push,
        )
        .await?;

        let pr_resp: Value = self
            .http
            .post(format!(
                "https://api.github.com/repos/{}/{}/pulls",
                owner, repo
            ))
            .header("Authorization", format!("Bearer {}", scoped.token))
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "StormMCP-Cloud")
            .json(&json!({
                "title": title,
                "body": body,
                "head": head,
                "base": base
            }))
            .send()
            .await
            .map_err(|e| format!("GitHub PR creation failed: {}", e))?
            .error_for_status()
            .map_err(|e| format!("GitHub PR creation error: {}", e))?
            .json()
            .await
            .map_err(|e| format!("Invalid PR JSON: {}", e))?;

        Ok(json!({
            "number": pr_resp.get("number"),
            "htmlUrl": pr_resp.get("html_url"),
            "state": pr_resp.get("state")
        }))
    }

    async fn forward_to_storm_mcp(
        &self,
        session: &UserSession,
        tool_name: &str,
        args: &Value,
    ) -> Result<Value, String> {
        let workspace = self
            .sessions
            .lock()
            .await
            .get(&session.github_user_id)
            .cloned()
            .ok_or("No open repository. Call storm_repo_open(owner, repo) first.")?;

        let (result, invalidate_workspace) = {
            let mut ws = workspace.lock().await;
            let UserWorkspace {
                stdin,
                stdout,
                child,
                next_req_id,
                last_used,
                ..
            } = &mut *ws;
            *last_used = Instant::now();
            let req_id = *next_req_id;
            *next_req_id = (*next_req_id)
                .checked_add(1)
                .ok_or_else(|| "JSON-RPC request id space exhausted".to_string())?;

            match rpc_call(
                stdin,
                stdout,
                req_id,
                "tools/call",
                json!({ "name": tool_name, "arguments": args }),
            )
            .await
            {
                Ok(resp) => {
                    if let Some(res) = resp.get("result") {
                        (Ok(res.clone()), false)
                    } else if let Some(err) = resp.get("error") {
                        (Err(format!("storm-mcp error: {}", err)), false)
                    } else {
                        (Err("Invalid response from storm-mcp".to_string()), true)
                    }
                }
                Err(error) => {
                    // A timed-out or desynchronized stdio stream cannot safely be reused.
                    let _ = child.kill().await;
                    (Err(error), true)
                }
            }
        };

        if invalidate_workspace {
            let mut guard = self.sessions.lock().await;
            if guard
                .get(&session.github_user_id)
                .is_some_and(|current| Arc::ptr_eq(current, &workspace))
            {
                guard.remove(&session.github_user_id);
            }
        }
        result
    }
}

async fn spawn_storm_mcp(
    bin: &Path,
    cwd: &Path,
) -> Result<(Child, ChildStdin, BufReader<ChildStdout>), String> {
    let mut child = Command::new(bin)
        .kill_on_drop(true)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn storm-mcp '{}': {}", bin.display(), e))?;
    let stdin = child
        .stdin
        .take()
        .ok_or("Failed to open stdin for storm-mcp")?;
    let stdout = child
        .stdout
        .take()
        .ok_or("Failed to open stdout for storm-mcp")?;
    Ok((child, stdin, BufReader::new(stdout)))
}

async fn read_bounded_line<R>(reader: &mut R, max_bytes: usize) -> Result<Option<String>, String>
where
    R: AsyncBufRead + Unpin,
{
    let mut bytes = Vec::with_capacity(1024);
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|e| format!("Failed reading from storm-mcp: {}", e))?;
        if available.is_empty() {
            return if bytes.is_empty() {
                Ok(None)
            } else {
                Err("storm-mcp closed stdout before completing a JSON-RPC line".to_string())
            };
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take_len = newline.map_or(available.len(), |position| position + 1);
        if bytes.len().saturating_add(take_len) > max_bytes {
            return Err(format!(
                "storm-mcp response exceeded the {} byte protocol line limit",
                max_bytes
            ));
        }
        bytes.extend_from_slice(&available[..take_len]);
        reader.consume(take_len);
        if newline.is_some() {
            break;
        }
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|e| format!("storm-mcp response was not valid UTF-8: {}", e))
}

fn validate_rpc_response_id(response: &Value, expected_id: u64) -> Result<(), String> {
    if response.get("id") == Some(&json!(expected_id)) {
        return Ok(());
    }
    Err(format!(
        "JSON-RPC response id mismatch: expected {}, received {}",
        expected_id,
        response
            .get("id")
            .map(Value::to_string)
            .unwrap_or_else(|| "<missing>".to_string())
    ))
}

async fn rpc_call(
    stdin: &mut ChildStdin,
    stdout: &mut BufReader<ChildStdout>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    let payload = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params
    });
    let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    line.push('\n');
    if line.len() > 8 * 1024 * 1024 {
        return Err("StormMCP request exceeded the 8 MiB protocol line limit".to_string());
    }
    tokio::time::timeout(Duration::from_secs(30), async {
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("Failed writing to storm-mcp: {}", e))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("Failed flushing storm-mcp stdin: {}", e))?;
        Ok::<(), String>(())
    })
    .await
    .map_err(|_| "Timed out writing request to storm-mcp after 30 seconds".to_string())??;

    let resp_line = tokio::time::timeout(
        Duration::from_secs(120),
        read_bounded_line(stdout, 8 * 1024 * 1024),
    )
    .await
    .map_err(|_| "Timed out waiting 120 seconds for storm-mcp response".to_string())??
    .ok_or_else(|| "storm-mcp process exited unexpectedly".to_string())?;
    let response: Value = serde_json::from_str(&resp_line)
        .map_err(|e| format!("Invalid JSON from storm-mcp: {}", e))?;
    validate_rpc_response_id(&response, id)?;
    Ok(response)
}

async fn run_git_with_token(args: &[&str], cwd: &Path, token: &str) -> Result<String, String> {
    let credentials = format!("x-access-token:{}", token);
    let encoded_credentials =
        base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes());
    let auth_header = format!("AUTHORIZATION: basic {}", encoded_credentials);
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
        .env("GIT_CONFIG_VALUE_0", &auth_header)
        .output()
        .await
        .map_err(|e| format!("Failed to invoke authenticated git: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let sanitized = scrub_tokens(&stderr)
            .replace(token, "[REDACTED]")
            .replace(&encoded_credentials, "[REDACTED]")
            .replace(&auth_header, "[REDACTED]");
        return Err(format!(
            "authenticated git command failed: {}",
            sanitized.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

async fn run_git(args: &[&str], cwd: &Path) -> Result<String, String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .map_err(|e| format!("Failed to invoke git: {}", e))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        // Never leak access tokens in git error messages.
        let sanitized = scrub_tokens(&stderr);
        return Err(format!("git command failed: {}", sanitized.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

fn scrub_tokens(s: &str) -> String {
    let mut out = s.to_string();
    let mut search_from = 0usize;
    let marker = "x-access-token:";
    let replacement = "x-access-token:***";
    while let Some(rel) = out[search_from..].find(marker) {
        let start = search_from + rel;
        if let Some(at_rel) = out[start..].find('@') {
            out.replace_range(start..(start + at_rel), replacement);
            search_from = start + replacement.len();
        } else {
            break;
        }
    }
    out
}

pub fn validate_github_ident(val: &str, field: &str) -> Result<(), String> {
    if val.is_empty()
        || val.len() > 100
        || val == "."
        || val == ".."
        || !val
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!("Invalid GitHub {} identifier: '{}'", field, val));
    }
    Ok(())
}

pub fn validate_git_ref(branch: &str) -> Result<(), String> {
    if branch.is_empty()
        || branch.len() > 200
        || branch.starts_with('-')
        || branch.contains("..")
        || !branch
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        return Err(format!("Invalid Git branch name: '{}'", branch));
    }
    Ok(())
}

fn normalize_selected_path(path: &str) -> Result<String, String> {
    let normalized = path.trim_start_matches("./").trim_end_matches('/');
    if normalized.is_empty() {
        return Ok(".".to_string());
    }
    if normalized.contains('\\') {
        return Err(format!(
            "Refusing repository path with a backslash: '{}'",
            path
        ));
    }
    Ok(normalized.to_string())
}

fn selected_path_covers(selected: &str, staged_path: &str) -> bool {
    selected == "."
        || staged_path == selected
        || staged_path
            .strip_prefix(selected)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

pub fn isolated_workspace_dir(base: &Path, user_id: u64, owner: &str, repo: &str) -> PathBuf {
    base.join(format!("u_{}", user_id))
        .join(format!("{}__{}", owner, repo))
}

fn ok_tool_json(v: &Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": serde_json::to_string_pretty(v).unwrap_or_default() }]
    })
}

fn err_tool_text(msg: impl Into<String>) -> Value {
    json!({
        "isError": true,
        "content": [{ "type": "text", "text": msg.into() }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_github_idents_and_isolates_user_paths() {
        assert!(validate_github_ident("m4ohamed", "owner").is_ok());
        assert!(validate_github_ident("StormMCP", "repo").is_ok());
        assert!(validate_github_ident("../etc", "owner").is_err());
        assert!(validate_git_ref("feat/cloud-v1").is_ok());
        assert!(validate_git_ref("--upload-pack=sh").is_err());

        let base = Path::new("/tmp/storm-cloud");
        let u1 = isolated_workspace_dir(base, 101, "alice", "app");
        let u2 = isolated_workspace_dir(base, 202, "alice", "app");
        assert_ne!(u1, u2);
    }

    #[test]
    fn selected_push_paths_are_normalized_before_coverage_checks() {
        let selected = normalize_selected_path("./src/").unwrap();
        assert_eq!(selected, "src");
        assert!(selected_path_covers(&selected, "src/main.rs"));
        assert!(selected_path_covers(&selected, "src"));
        assert!(!selected_path_covers(&selected, "src2/main.rs"));
        assert_eq!(normalize_selected_path("./").unwrap(), ".");
        assert!(normalize_selected_path("src\\main.rs").is_err());
    }

    #[test]
    fn scrub_tokens_redacts_git_credentials() {
        let raw =
            "fatal: unable to access 'https://x-access-token:ghs_SECRET123@github.com/a/b.git/'";
        let clean = scrub_tokens(raw);
        assert!(!clean.contains("ghs_SECRET123"));
        assert!(clean.contains("x-access-token:***@github.com"));
    }
}

#[cfg(test)]
mod rpc_response_tests {
    use super::*;

    #[test]
    fn accepts_only_the_matching_numeric_request_id() {
        assert!(
            validate_rpc_response_id(&json!({ "jsonrpc": "2.0", "id": 7, "result": {} }), 7)
                .is_ok()
        );
    }

    #[tokio::test]
    async fn reads_bounded_json_rpc_lines() {
        let (mut writer, reader) = tokio::io::duplex(32);
        writer.write_all(b"ok\n").await.unwrap();
        drop(writer);
        let mut reader = BufReader::new(reader);
        assert_eq!(
            read_bounded_line(&mut reader, 32).await.unwrap().as_deref(),
            Some("ok\n")
        );
    }

    #[tokio::test]
    async fn rejects_json_rpc_lines_over_the_configured_limit() {
        let (mut writer, reader) = tokio::io::duplex(32);
        writer.write_all(b"12345\n").await.unwrap();
        drop(writer);
        let mut reader = BufReader::new(reader);
        assert!(read_bounded_line(&mut reader, 4).await.is_err());
    }

    #[test]
    fn rejects_mismatched_or_missing_request_ids() {
        assert!(validate_rpc_response_id(&json!({ "id": 8, "result": {} }), 7).is_err());
        assert!(validate_rpc_response_id(&json!({ "result": {} }), 7).is_err());
    }
}
