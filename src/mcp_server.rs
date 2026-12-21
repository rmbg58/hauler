//! MCP stdio server exposing the download tools to AI agents.
//! Every tool returns a JSON string so agents can parse results deterministically.
use crate::app::App;
use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters,
    schemars,
    tool, tool_router, tool_handler,
    transport::stdio,
    ServerHandler, ServiceExt,
};
use std::sync::Arc;

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct SubmitParams {
    /// URL to download: http(s)://..., magnet:?xt=... for BitTorrent, or a GitHub
    /// repository/archive URL (routed to repo mode automatically, no need to choose)
    pub url: String,
    /// Output file path (absolute recommended). For torrents and GitHub repositories
    /// this is the target directory.
    pub output: String,
    /// Number of parallel connections (default from settings.json, 16; max 64)
    #[serde(default)]
    pub connections: Option<usize>,
    /// Expected SHA-256 checksum for integrity verification
    #[serde(default)]
    pub sha256: Option<String>,
    /// Disable mirror routing and use the original URL only
    #[serde(default)]
    pub no_mirror: bool,
    /// Extra request headers, each formatted as "Key: Value" (e.g. for private repos)
    #[serde(default)]
    pub headers: Option<Vec<String>>,
    /// Shorthand for `Authorization: Bearer <token>` (HuggingFace gated models, signed URLs)
    #[serde(default)]
    pub bearer: Option<String>,
    /// Start downloading immediately
    #[serde(default)]
    pub start: bool,
    /// Aggregate bandwidth cap, e.g. "5M", "500K", "0" for unlimited. Shared by all connections.
    #[serde(default)]
    pub max_speed: Option<String>,
    /// Send credential headers to mirror hosts as well (default false: mirrors are
    /// third parties and never see Authorization/Cookie). Enable only for sources
    /// that answer exclusively through their mirror.
    #[serde(default)]
    pub mirror_auth: bool,
    /// Re-probe and re-download even if this URL/output already has a task
    /// (for fixed URLs whose content changed). An existing failed task is
    /// always re-probed automatically.
    #[serde(default)]
    pub refresh: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RepoParams {
    /// GitHub repository URL: https://github.com/o/r, .../tree/<branch>/<subdir>, or a codeload zip URL
    pub url: String,
    /// Destination directory that receives the file tree
    pub dir: String,
    /// Parallel file downloads (default 16, max 64)
    #[serde(default)]
    pub connections: Option<usize>,
    /// GitHub token for private repos and higher API rate limits
    #[serde(default)]
    pub token: Option<String>,
    /// Aggregate bandwidth cap, e.g. "5M"
    #[serde(default)]
    pub max_speed: Option<String>,
    /// Override the branch/tag/commit taken from the URL
    #[serde(default)]
    pub git_ref: Option<String>,
    /// Override the subdirectory taken from the URL
    #[serde(default)]
    pub subdir: Option<String>,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct IdParams {
    /// Task ID returned by download_submit
    pub id: String,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct RemoveParams {
    /// Task IDs to remove. May be empty when finished=true.
    #[serde(default)]
    pub ids: Vec<String>,
    /// Remove every task that already reached a terminal state
    #[serde(default)]
    pub finished: bool,
    /// Also delete the downloaded files from disk
    #[serde(default)]
    pub delete_files: bool,
}

#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
pub struct WaitParams {
    /// Task ID returned by download_submit
    pub id: String,
    /// Maximum seconds to wait (default 3600)
    #[serde(default = "default_timeout")]
    pub timeout: u64,
}

fn default_timeout() -> u64 { 3600 }

#[derive(Clone)]
pub struct DownloadMcpServer {
    app: Arc<App>,
    work_dir: std::path::PathBuf,
}

impl DownloadMcpServer {
    pub fn new(app: App, work_dir: std::path::PathBuf) -> Self {
        Self { app: Arc::new(app), work_dir }
    }
}

#[tool_router]
impl DownloadMcpServer {
    #[tool(description = "Submit a download task. Accepts http(s) URLs and magnet links. Returns task_id with candidates (mirrors). Set start=true to begin immediately; if the wait times out the download keeps running and the result has timed_out=true (call download_wait to continue).")]
    async fn download_submit(&self, Parameters(p): Parameters<SubmitParams>) -> String {
        let headers = match crate::cli::parse_headers(
            p.headers.as_deref().unwrap_or(&[]),
            p.bearer.as_deref(),
        ) {
            Ok(h) => h,
            Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        };
        let cap = match p.max_speed.as_deref() {
            Some(s) => match crate::ratelimit::parse_speed(s) {
                Ok(v) => Some(v),
                Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
            },
            None => None,
        };
        let result = self
            .app
            .submit(&p.url, &p.output, p.connections, p.sha256, p.no_mirror, headers, cap, p.mirror_auth, p.refresh)
            .await;
        let mut v = match result {
            Ok(r) => serde_json::to_value(&r).unwrap_or_default(),
            Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}),
        };
        if p.start {
            if let Some(id) = v.get("task_id").and_then(|x| x.as_str()).map(str::to_string) {
                match self.app.wait(&id, 3600).await {
                    Ok(r) => v = serde_json::to_value(&r).unwrap_or_default(),
                    Err(e) => v = serde_json::json!({"ok": false, "error": e.to_string()}),
                }
            }
        }
        v.to_string()
    }

    #[tool(description = "Start or resume a download task by ID.")]
    async fn download_start(&self, Parameters(p): Parameters<IdParams>) -> String {
        json_of(self.app.start(&p.id).await)
    }

    #[tool(description = "Query task status: progress, speed, and reliable completion flag. Never judges completion by file size.")]
    async fn download_status(&self, Parameters(p): Parameters<IdParams>) -> String {
        json_of(self.app.status(&p.id).await)
    }

    #[tool(description = "Wait until a task finishes or timeout expires. A timeout is NOT a failure: returns ok=true, complete=false, timed_out=true, status=active; the download keeps running, call download_wait again.")]
    async fn download_wait(&self, Parameters(p): Parameters<WaitParams>) -> String {
        json_of(self.app.wait(&p.id, p.timeout).await)
    }

    #[tool(description = "List all download tasks.")]
    async fn download_list(&self) -> String {
        json_of(self.app.list().await)
    }

    #[tool(description = "Pause an active download task.")]
    async fn download_pause(&self, Parameters(p): Parameters<IdParams>) -> String {
        json_of(self.app.pause(&p.id).await)
    }

    #[tool(description = "Cancel a download task.")]
    async fn download_cancel(&self, Parameters(p): Parameters<IdParams>) -> String {
        json_of(self.app.cancel(&p.id).await)
    }

    #[tool(description = "Diagnose why a download is slow: checks Range support, connection count, and mirror usage, then suggests a fix.")]
    async fn download_diagnose(&self, Parameters(p): Parameters<IdParams>) -> String {
        json_of(self.app.diagnose(&p.id).await)
    }

    #[tool(description = "Delete task records. Set finished=true to clear every completed, failed and canceled task at once. Downloaded files are kept unless delete_files=true. Refuses to remove a task that is still running; cancel it first.")]
    async fn download_remove(&self, Parameters(p): Parameters<RemoveParams>) -> String {
        json_of(self.app.remove(&p.ids, p.finished, p.delete_files).await)
    }

    #[tool(description = "Download a whole GitHub repository as individual files instead of a ZIP. Files are pulled from raw.githubusercontent.com in parallel, each verified against its git blob SHA-1, resumable per file, with duplicate blobs hard-linked once. Much faster and safer than a zip on throttled cross-border links.")]
    async fn download_repo(&self, Parameters(p): Parameters<RepoParams>) -> String {
        let mut repo_ref = match crate::repo::parse_github_url(&p.url) {
            Ok(r) => r,
            Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
        };
        if let Some(r) = p.git_ref {
            repo_ref.git_ref = Some(r);
        }
        if let Some(s) = p.subdir {
            let s = s.trim().trim_matches('/').to_string();
            if !s.is_empty() {
                repo_ref.subdir = Some(s);
            }
        }
        let cap = match p.max_speed.as_deref() {
            Some(s) => match crate::ratelimit::parse_speed(s) {
                Ok(v) => v,
                Err(e) => return serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
            },
            None => 0,
        };
        let opts = crate::repo::RepoOptions {
            concurrency: p.connections.unwrap_or(crate::repo::DEFAULT_CONCURRENCY),
            token: p.token,
            max_speed: cap,
            state_dir: self.work_dir.clone(),
            ..Default::default()
        };
        json_of(crate::repo::download_repo(repo_ref, std::path::Path::new(&p.dir), opts).await)
    }
}

// Keep the version literal in sync with Cargo.toml (the macro rejects expressions).
#[tool_handler(name = "hauler", version = "0.2.15",
    instructions = "High-performance agent-native downloader. Multi-connection Range download with automatic mirror routing, optional BitTorrent/magnet support, auth headers, aggregate bandwidth caps (max_speed), reliable completion detection, and structured JSON output. GitHub repository and archive URLs are automatically routed to fast per-file repo mode when passed to download_submit; use download_repo only when you need an explicit token, ref or subdirectory override. Use download_submit then download_wait.")]
impl ServerHandler for DownloadMcpServer {}

fn json_of<T: serde::Serialize>(r: Result<T>) -> String {
    match r {
        // Never interpolate an error string into JSON by hand: a message with a
        // quote or a newline (a path, a header echo) would produce invalid JSON
        // and the agent would see a parse failure instead of the real reason.
        Ok(v) => serde_json::to_string(&v)
            .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": e.to_string()}).to_string()),
        Err(e) => serde_json::json!({"ok": false, "error": e.to_string()}).to_string(),
    }
}

pub async fn serve(work_dir: std::path::PathBuf) -> Result<()> {
    let app = App::new(work_dir.clone())?;
    let server = DownloadMcpServer::new(app, work_dir);
    let service = server.serve(stdio()).await?;
    service.waiting().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    /// `#[tool_handler]` only accepts a literal, so the version cannot be
    /// `env!("CARGO_PKG_VERSION")`. This guard fails the build's test run the
    /// moment the two drift apart - 0.2.11 through 0.2.13 all shipped reporting
    /// 0.2.10 to every MCP client.
    #[test]
    fn mcp_version_matches_the_crate_version() {
        let want = format!("version = \"{}\"", env!("CARGO_PKG_VERSION"));
        assert!(
            include_str!("mcp_server.rs").contains(&want),
            "MCP tool version is stale: expected {} in mcp_server.rs",
            want
        );
    }
}
