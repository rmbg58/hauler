//! CLI: every command prints ONLY JSON to stdout. Diagnostics go to stderr.
use crate::app::App;
use crate::install;
use crate::ratelimit::parse_speed;
use crate::repo::{self, RepoOptions};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::{Path, PathBuf};

#[derive(Parser)]
#[command(name = "hauler", version, about = "Agent-native high-performance downloader")]
pub struct Cli {
    /// State directory: task state (`tasks.json`) and the default output location.
    /// Use an absolute path when agents start hauler, since they have no login shell.
    #[arg(long, env = "HAULER_DIR", default_value = "./downloads")]
    pub dir: String,

    /// Proxy for every request: http://127.0.0.1:7890, https://…, socks5://…
    /// Overrides `proxy` in settings.json. Without it, HTTP(S)_PROXY is used.
    #[arg(long, global = true)]
    pub proxy: Option<String>,

    /// Skip TLS certificate verification (MITM proxies with an untrusted CA,
    /// self-signed LAN endpoints). Equivalent to `insecure_tls` in settings.
    #[arg(long, global = true)]
    pub insecure: bool,

    /// Save a `text/html` response instead of refusing it. A page URL is not a
    /// file; this is the escape hatch for people who really want the page.
    #[arg(long = "allow-html", global = true)]
    pub allow_html: bool,

    /// Extra PEM bundle of root certificates (private CA not in the system store)
    #[arg(long = "cacert", global = true, value_name = "PEM")]
    pub cacert: Option<String>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Submit a download task (returns task_id)
    Submit {
        /// http(s):// URL, magnet:?xt=..., or a link to a .torrent file
        url: String,
        /// Destination file path (for torrents: a directory)
        #[arg(long)]
        output: String,
        /// Parallel Range connections [default: auto, chosen from file size]
        #[arg(long, short = 'c')]
        connections: Option<usize>,
        /// Verify the finished file against this SHA-256 (hex); a mismatch fails the task
        #[arg(long)]
        sha256: Option<String>,
        /// Talk to the origin only, never to a mirror host
        #[arg(long)]
        no_mirror: bool,
        /// Extra request header, repeatable. Accepts "Key: Value" or "Key=Value".
        #[arg(long = "header", short = 'H', value_name = "KEY: VALUE")]
        header: Vec<String>,
        /// Shorthand for `Authorization: Bearer <TOKEN>` (HF/private repos, signed URLs)
        #[arg(long)]
        bearer: Option<String>,
        /// Start downloading immediately after submit
        #[arg(long)]
        start: bool,
        /// Aggregate bandwidth cap shared by all connections, e.g. `5M`, `500K`, `0` = unlimited
        #[arg(long)]
        max_speed: Option<String>,
        /// Also send credentials to mirror hosts. Off by default: a mirror is a
        /// third party and only the origin should see your token.
        #[arg(long)]
        mirror_auth: bool,
        /// Re-probe and re-download even if a task for this URL/output already
        /// exists (use when a fixed URL's content changed, e.g. nightly builds).
        #[arg(long)]
        refresh: bool,
    },
    /// Download a GitHub repository file-by-file: parallel, per-file verified, resumable
    Repo {
        /// https://github.com/o/r, .../tree/<branch>/<subdir>, or a codeload zip URL
        url: String,
        /// Destination directory that receives the file tree
        dir: String,
        /// Parallel file downloads [default: 24]
        #[arg(long, short = 'c')]
        connections: Option<usize>,
        /// GitHub token: private repos + higher API limits [env: GITHUB_TOKEN]
        #[arg(long, env = "GITHUB_TOKEN")]
        token: Option<String>,
        /// Aggregate bandwidth cap, e.g. `5M`, `0` = unlimited
        #[arg(long)]
        max_speed: Option<String>,
        /// Override the branch/tag/commit taken from the URL
        #[arg(long = "ref")]
        git_ref: Option<String>,
        /// Override the subdirectory taken from the URL
        #[arg(long)]
        subdir: Option<String>,
        /// Skip the codeload archive fast path (one request per file)
        #[arg(long = "no-archive")]
        no_archive: bool,
    },
    /// Start or resume a task
    Start {
        /// Task id returned by `submit`
        id: String,
    },
    /// Query task status
    Status {
        /// Task id returned by `submit`
        id: String,
    },
    /// Wait for completion, returns final structured result
    Wait {
        /// Task id returned by `submit`
        id: String,
        /// Give up after this many seconds (the download keeps its progress)
        #[arg(long, default_value_t = 3600)]
        timeout: u64,
    },
    /// List all tasks
    List {},
    /// Pause a task; progress stays on disk
    Pause {
        /// Task id returned by `submit`
        id: String,
    },
    /// Cancel a task. Bytes already on disk are kept (run `start` to resume)
    Cancel {
        /// Task id returned by `submit`
        id: String,
    },
    /// Explain why a download is slow and what would make it faster
    Diagnose {
        /// Task id returned by `submit`
        id: String,
    },
    /// Delete task records. The downloaded files are kept unless `--delete-file`
    Remove {
        /// Task ids. Omit when using `--finished`
        ids: Vec<String>,
        /// Remove every task that already finished (complete, failed or canceled)
        #[arg(long)]
        finished: bool,
        /// Also delete the downloaded files from disk
        #[arg(long)]
        delete_file: bool,
    },
    /// Register hauler with every AI agent found on this machine (MCP + skill)
    Install {
        /// Where agents should save downloads [default: ~/Downloads/hauler]
        #[arg(long)]
        download_dir: Option<PathBuf>,
        /// Directory that receives the hauler binary [default: ~/.local/bin]
        #[arg(long)]
        bin_dir: Option<PathBuf>,
        /// Extra skill directory to install into, repeatable
        #[arg(long = "skill-dir")]
        skill_dir: Vec<PathBuf>,
        /// Show what would change without touching anything
        #[arg(long)]
        dry_run: bool,
        /// Print the config snippet to paste in manually, change nothing
        #[arg(long)]
        print: bool,
        /// Remove hauler from every config it was added to
        #[arg(long)]
        uninstall: bool,
        /// Skip MCP registration (skill only)
        #[arg(long)]
        no_mcp: bool,
        /// Skip skill installation (MCP only)
        #[arg(long)]
        no_skill: bool,
        /// Do not copy the binary to the bin directory
        #[arg(long)]
        no_copy: bool,
    },
    /// Start MCP stdio server (for AI agents)
    Mcp {},
    #[cfg(feature = "gui")]
    /// Launch the lightweight GUI (compiled only with --features gui)
    Gui {},
}

impl Cli {
    /// Settings first, explicit flags last: a command-line `--proxy` must beat
    /// a value someone else wrote into the shared settings file.
    fn client_options(&self, work_dir: &Path) -> crate::engine::ClientOptions {
        let mut opts = crate::engine::ClientOptions::from_settings(work_dir);
        if let Some(p) = self.proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            opts.proxy = Some(p.to_string());
        }
        if self.insecure {
            opts.insecure_tls = true;
        }
        if self.allow_html {
            opts.allow_html = true;
        }
        if let Some(p) = self.cacert.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            opts.ca_bundle = Some(PathBuf::from(p));
        }
        opts
    }

    pub async fn run(self) -> Result<()> {
        let work_dir = std::path::PathBuf::from(&self.dir);
        // Resolve the network policy once, before the match: every branch that
        // builds a transfer (task engine, repo driver) shares it, and computing
        // it after a pattern has moved `self` would not compile.
        let client_options = self.client_options(&work_dir);

        // `install` is pure setup: no engine, no task state, no download directory.
        // Dispatch it before App::new so `hauler install` cannot leave a stray
        // ./downloads behind in whatever directory the user happened to stand in.
        if let Commands::Install {
            download_dir,
            bin_dir,
            skill_dir,
            dry_run,
            print,
            uninstall,
            no_mcp,
            no_skill,
            no_copy,
        } = self.command
        {
            let download_dir = match download_dir {
                Some(d) => absolutize(&d),
                // Respect an explicitly moved state directory instead of
                // inventing a second location the agent would never find.
                None if self.dir != "./downloads" => absolutize(&work_dir),
                None => install::default_download_dir(),
            };
            let bin_dir = bin_dir.unwrap_or_else(install::default_bin_dir);
            // Copy the binary first: the path we register has to outlive this
            // process, and a path inside target/release/ does not.
            let binary = if no_copy {
                std::env::current_exe()?
            } else {
                install::install_binary(&bin_dir, dry_run)?
            };

            let opts = install::Options {
                dry_run,
                uninstall,
                download_dir: download_dir.clone(),
                binary: binary.clone(),
                extra_skill_dirs: skill_dir,
                skip_mcp: no_mcp,
                skip_skill: no_skill,
            };

            if print {
                // Manual path: print what to paste, touch nothing.
                let doc = serde_json::json!({ "mcpServers": { "hauler": install::mcp_entry(&opts) } });
                println!("{}", serde_json::to_string_pretty(&doc)?);
                eprintln!("# Codex CLI (~/.codex/config.toml):");
                eprint!("{}", install::codex_block(&opts));
                return Ok(());
            }

            if !dry_run && !uninstall {
                std::fs::create_dir_all(&download_dir)?;
            }
            let report = install::run(&opts)?;

            println!("hauler install");
            println!();
            println!("  binary     {}", binary.display());
            println!("  downloads  {}", download_dir.display());
            println!();
            if report.lines.is_empty() {
                println!("  no agent found on this machine - nothing to register");
            }
            for line in &report.lines {
                println!("  {}", line);
            }
            println!();
            if dry_run {
                println!("Dry run: nothing was written.");
            } else if uninstall {
                println!("{} change(s).", report.changed);
            } else if report.changed > 0 {
                println!("{} change(s) made. Restart the client so it picks up the server.", report.changed);
            } else {
                println!("Already installed - nothing to change.");
            }
            if report.skipped > 0 {
                println!("{} target(s) skipped (client not installed, or existing config unreadable).", report.skipped);
            }
            if !no_copy && !uninstall && !install::on_path(&bin_dir) {
                println!();
                println!("Note: {} is not on PATH. The config above uses the absolute path,", bin_dir.display());
                println!("so agents work regardless; add it to PATH only for shell use.");
            }
            return Ok(());
        }

        // Commands that only read or edit the task list must not pay for an HTTP
        // client: on macOS the native root store costs ~190 ms per invocation,
        // and a `list` that opens no socket should stay at process start cost.
        let needs_network = matches!(
            self.command,
            Commands::Submit { .. } | Commands::Start { .. } | Commands::Repo { .. }
        );
        let app = if needs_network {
            App::new_with(work_dir.clone(), client_options.clone())?
        } else {
            App::new_state_only(work_dir.clone())?.with_spawn_options(client_options.clone())
        };

        match self.command {
            Commands::Install { .. } => {
                // Handled above; reaching here means the dispatch order broke.
                anyhow::bail!("`install` must be dispatched before the engine starts");
            }
            Commands::Mcp {} => {
                // Dispatched from main.rs, which must set up the runtime itself.
                anyhow::bail!("`mcp` must be dispatched from main");
            }
            #[cfg(feature = "gui")]
            Commands::Gui {} => {
                // Same: eframe must own the process main thread.
                anyhow::bail!("`gui` must be dispatched from main");
            }
            Commands::Submit {
                url,
                output,
                connections,
                sha256,
                no_mirror,
                header,
                bearer,
                start: start_now,
                max_speed,
                mirror_auth,
                refresh,
            } => {
                let headers = parse_headers(&header, bearer.as_deref())?;
                let cap = match max_speed.as_deref() {
                    Some(s) => Some(parse_speed(s)?),
                    None => None,
                };
                let r = app
                    .submit(&url, &output, connections, sha256, no_mirror, headers, cap, mirror_auth, refresh)
                    .await?;
                if start_now {
                    // The transfer runs in a detached child (see App::wait), so
                    // it survives this command's own timeout being killed.
                    let r = app.wait(&r.task_id, 3600).await?;
                    emit_result(&r)?;
                } else {
                    println!("{}", serde_json::to_string(&r)?);
                }
            }
            Commands::Repo { url, dir, connections, token, max_speed, git_ref, subdir, no_archive } => {
                let mut repo_ref = repo::parse_github_url(&url)?;
                if let Some(r) = git_ref {
                    repo_ref.git_ref = Some(r);
                }
                if let Some(s) = subdir {
                    let s = s.trim().trim_matches('/').to_string();
                    if !s.is_empty() {
                        repo_ref.subdir = Some(s);
                    }
                }
                let cap = match max_speed.as_deref() {
                    Some(s) => parse_speed(s)?,
                    None => 0,
                };
                let out = repo::download_repo(
                    repo_ref,
                    Path::new(&dir),
                    RepoOptions {
                        concurrency: connections.unwrap_or(repo::DEFAULT_CONCURRENCY),
                        token,
                        max_speed: cap,
                        state_dir: work_dir.clone(),
                        client: client_options.clone(),
                        archive: !no_archive,
                        ..Default::default()
                    },
                )
                .await?;
                println!("{}", serde_json::to_string(&out)?);
                if !out.ok {
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                    std::process::exit(1);
                }
            }
            Commands::Start { id } => {
                let r = app.start(&id).await?;
                println!("{}", serde_json::to_string(&r)?);
            }
            Commands::Status { id } => {
                let r = app.status(&id).await?;
                println!("{}", serde_json::to_string(&r)?);
            }
            Commands::Wait { id, timeout } => {
                let r = app.wait(&id, timeout).await?;
                emit_result(&r)?;
            }
            Commands::List {} => {
                let r = app.list().await?;
                println!("{}", serde_json::to_string(&r)?);
            }
            Commands::Pause { id } => {
                let r = app.pause(&id).await?;
                println!("{}", serde_json::to_string(&r)?);
            }
            Commands::Cancel { id } => {
                let r = app.cancel(&id).await?;
                println!("{}", serde_json::to_string(&r)?);
            }
            Commands::Diagnose { id } => {
                let r = app.diagnose(&id).await?;
                println!("{}", serde_json::to_string(&r)?);
            }
            Commands::Remove { ids, finished, delete_file } => {
                let r = app.remove(&ids, finished, delete_file).await?;
                println!("{}", serde_json::to_string(&r)?);
            }
        }
        Ok(())
    }
}

/// Print one TaskResult as the command's only stdout JSON. A task result with
/// `ok:false` (failed, canceled) exits 1 so shell callers can rely on the exit
/// code; a wait timeout is `ok:true, complete:false, timed_out:true` and exits 0.
fn emit_result(r: &crate::model::TaskResult) -> Result<()> {
    println!("{}", serde_json::to_string(r)?);
    if !r.ok {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        std::process::exit(1);
    }
    Ok(())
}

/// Agents spawn MCP servers with no login shell and an unspecified working
/// directory, so every path we write into a config must be absolute.
fn absolutize(p: &Path) -> PathBuf {
    if p.is_absolute() {
        return p.to_path_buf();
    }
    std::env::current_dir()
        .map(|c| c.join(p))
        .unwrap_or_else(|_| p.to_path_buf())
}

/// Turn CLI header flags into an ordered header list.
/// Accepts both `Key: Value` (HTTP convention) and `Key=Value` (flag-friendly).
pub fn parse_headers(raw: &[String], bearer: Option<&str>) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = Vec::new();
    if let Some(t) = bearer {
        out.push(("Authorization".to_string(), format!("Bearer {}", t.trim())));
    }
    for h in raw {
        let (k, v) = h
            .split_once(':')
            .or_else(|| h.split_once('='))
            .ok_or_else(|| anyhow::anyhow!("invalid header {:?}, expected 'Key: Value'", h))?;
        let (k, v) = (k.trim(), v.trim());
        if k.is_empty() {
            anyhow::bail!("invalid header {:?}: empty name", h);
        }
        out.push((k.to_string(), v.to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::parse_headers;

    #[test]
    fn bearer_becomes_authorization_header() {
        let h = parse_headers(&[], Some("sk-abc ")).unwrap();
        assert_eq!(h, vec![("Authorization".to_string(), "Bearer sk-abc".to_string())]);
    }

    #[test]
    fn accepts_colon_and_equals_forms() {
        let raw = vec!["X-A: 1".to_string(), "X-B=2".to_string()];
        let h = parse_headers(&raw, None).unwrap();
        assert_eq!(h[0], ("X-A".to_string(), "1".to_string()));
        assert_eq!(h[1], ("X-B".to_string(), "2".to_string()));
    }

    #[test]
    fn rejects_header_without_separator() {
        assert!(parse_headers(&["broken".to_string()], None).is_err());
    }

    #[test]
    fn rejects_empty_name() {
        assert!(parse_headers(&[": value".to_string()], None).is_err());
    }
}
