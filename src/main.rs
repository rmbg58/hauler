mod app;
mod bt;
mod cli;
mod engine;
#[cfg(feature = "gui")]
mod gui;
mod install;
pub mod mirrors;
mod mcp_server;
mod model;
// Only the GUI needs a default output name; CLI/MCP callers always pass one.
// Kept in every build so its URL-naming rules remain under test.
#[allow(dead_code)]
mod naming;
mod ratelimit;
mod repo;
mod repo_task;
mod settings;

use clap::Parser;

fn main() -> anyhow::Result<()> {
    // Logs to stderr ONLY - stdout is reserved for JSON / MCP protocol
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    // Parse BEFORE dispatching. Sniffing `args[1] == "gui"` looked equivalent and
    // was not: `hauler --dir X gui` leaves "--dir" at args[1], so the GUI/mcp
    // branch silently never ran, the process fell through to clap, and cli.rs
    // panicked on `unreachable!()`. Reported symptom: the window never showed up,
    // or flashed for a fraction of a second. Let clap decide what the subcommand is
    // - it also makes `--dir` work for every subcommand instead of only some.
    let cli = cli::Cli::parse();
    let work_dir = std::path::PathBuf::from(&cli.dir);

    // MCP server owns its own runtime and stdio transport.
    if matches!(&cli.command, cli::Commands::Mcp {}) {
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(mcp_server::serve(work_dir));
    }

    // GUI mode (feature-gated): eframe owns a native event loop and must run on
    // the process main thread.
    #[cfg(feature = "gui")]
    if matches!(&cli.command, cli::Commands::Gui {}) {
        let rt = tokio::runtime::Runtime::new()?;
        let _guard = rt.enter(); // let the GUI's Handle::current() work
        return gui::run(work_dir);
    }

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(cli.run())
}
