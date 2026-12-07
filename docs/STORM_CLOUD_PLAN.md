# StormMCP Cloud — Architecture Plan & Decision Record (Render Free)

## 1. Goal
Build a standalone, multi-tenant cloud MCP gateway (**`crates/storm-cloud`**) that exposes **StormMCP** over **Streamable HTTP** with a **Public GitHub App + MCP OAuth 2.1**, deployable for free on **Render Free** (no credit card required), while keeping the 4 core local crates (`storm-ast`, `storm-spectral`, `storm-editor`, `storm-server`) 100% untouched for maximum local `stdio` speed.

Every user who connects (owner or any friend) authenticates with their own GitHub account, installs the GitHub App on only the repositories they approve, and can only access and push to repositories where GitHub confirms their collaborator permissions.

## 2. Problem Statement
1. **8-Hour OAuth Re-Authentication Friction**: Standard user-token MCP GitHub connectors expire frequently and require repeated manual re-authentication.
2. **Large-File Push Limits (`push_files`)**: Uploading large source files (e.g., `main.rs` > 100 KB) as full text payloads in a single API call risks truncation and breaks smooth multi-file workflows.
3. **Cloud-to-Repo Gap for Multi-User Sharing**: Cloud AI clients (Gemini, Antigravity, Claude) cannot spawn a local `stdio` binary on a user's machine; users need a one-click install & authorize link scoped strictly to their own repositories.

## 3. Targeted Problems, Free-Tier Constraints & Engineering Decisions

| Problem / Constraint | Root Cause | Engineering Decision |
| :--- | :--- | :--- |
| **8-hour OAuth expiry** | Short-lived user OAuth tokens | Use a **Public GitHub App** that mints fresh 1-hour `Installation Access Tokens` on demand via `RS256` App JWT |
| **Large-file push limits** | Sending full file contents via REST API | Run `git clone --depth 1` into an isolated workspace, edit surgically via `storm-mcp` (Tree-Sitter + WAL), and push via native `git push` |
| **Render Free RAM/CPU (`512 MB RAM`, `0.1 CPU`)** | Heavy Node/Python runtimes consume 100–150 MB idle | Write the gateway in **Rust (`axum` + `rustls`)** (~15 MB RAM idle), enforce `MAX_ACTIVE_SESSIONS`, shallow clones (`--depth 1`), and TTL workspace cleanup |
| **Render Free Postgres expires after 30 days** | Render free database policy | **Stateless architecture (Zero Database)**: HMAC-SHA256 signed session tokens carry `github_user_id` + `github_login`; repository permissions are verified live via GitHub App API |
| **15-minute idle spin-down & ephemeral disk** | Render Free Web Service lifecycle | Treat `/tmp/storm-cloud` strictly as an ephemeral cache; every edit is pushed to GitHub immediately so spin-downs never lose work |
| **Multi-tenant security isolation** | Multiple users sharing one deployment | Enforce per-request GitHub collaborator permission check (`pull` for open, `push` for push/PR), scoped single-repo installation tokens, strict identifier sanitization, and isolated `/tmp/storm-cloud/u_<user_id>/<owner>__<repo>` directories |
| **Preserving local `stdio` speed & binary size** | Bundling HTTP/OAuth into `storm-server` bloats local binaries | Keep `crates/storm-cloud` excluded from default workspace builds (`exclude = ["crates/storm-cloud"]`) and spawn the compiled `storm-mcp` binary over `stdio` inside the container |

## 4. Architecture

```mermaid
flowchart LR
    U["User (Owner or Friend)"] --> AI["MCP Client (Gemini / Antigravity / Claude)"]
    AI -->|"Streamable HTTP (/mcp)"| GW["storm-cloud (Rust/Axum on Render Free)"]
    GW -->|"First use: 401 + OAuth/Install Link"| GH["GitHub App (Install & OAuth)"]
    GH -->|"Callback: Stateless Signed Token"| GW
    GW -->|"RS256 JWT + Collaborator Permission Check"| GHAPI["GitHub API + git clone/push"]
    GW -->|"Isolated /tmp/storm-cloud/u_id/repo (stdio)"| CORE["storm-mcp Binary (23 Tools + WAL)"]
```

## 5. GitHub App Setup Checklist (One-Time)
1. Open **GitHub → Settings → Developer settings → GitHub Apps → New GitHub App**.
2. Set:
   - **GitHub App name**: `StormMCP` (or your unique slug, e.g., `storm-mcp-cloud`)
   - **Homepage URL**: `https://<your-render-service>.onrender.com`
   - **Callback URL**: `https://<your-render-service>.onrender.com/oauth/callback`
   - Check **Request user authorization (OAuth) during installation**
   - Uncheck **Active** under Webhook (not required for stateless live permission checks)
3. Repository permissions:
   - **Contents**: Read & write
   - **Pull requests**: Read & write
   - **Metadata**: Read-only (automatic)
4. Under **Where can this GitHub App be installed?**: select **Any account** (so friends can install it on their own repos).
5. Generate a **Client Secret** and a **Private Key (`.pem`)**.

## 6. Deploying to Render Free (`render.yaml`)

**OAuth security behavior:** `/oauth/authorize` accepts only exact redirect URIs listed in `OAUTH_ALLOWED_REDIRECT_URIS`. Redirect-based clients must use PKCE S256. OAuth state is bound to a short-lived HttpOnly/Secure/SameSite=Lax cookie and consumed once. The callback returns a random one-time authorization code (60-second lifetime); `/oauth/token` exchanges it for a separate signed access token (one-hour lifetime) and a rotating refresh token (30-day lifetime). Authorization state, codes, and refresh tokens are process-local, so in-flight authorization and refresh sessions must be restarted after a service restart. CORS is restricted to `ALLOWED_ORIGINS`; an empty list grants no browser origins.


1. In Render Dashboard, choose **New → Blueprint** and select `m4ohamed/StormMCP` (or deploy via `Dockerfile`).
2. Set the required secret environment variables:
   - `PUBLIC_BASE_URL`: `https://<your-service>.onrender.com`
   - `GITHUB_APP_ID`: your numeric GitHub App ID
   - `GITHUB_APP_SLUG`: your GitHub App URL slug (e.g., `storm-mcp-cloud`)
   - `GITHUB_CLIENT_ID`: GitHub App OAuth Client ID
   - `GITHUB_CLIENT_SECRET`: GitHub App OAuth Client Secret
   - `GITHUB_APP_PRIVATE_KEY`: full `.pem` contents (supports raw newlines, `\n`-escaped, or base64-encoded PEM)
   - `SESSION_SECRET`: random 32+ byte secret (`openssl rand -hex 32`)
   - `OAUTH_ALLOWED_REDIRECT_URIS`: comma-separated exact HTTPS callback URLs registered for MCP clients (no wildcard or prefix matching)
   - `ALLOWED_ORIGINS`: comma-separated browser origins (scheme + host + optional port); leave empty to disable cross-origin browser access
3. Connect any MCP client to `https://<your-service>.onrender.com/mcp`.
