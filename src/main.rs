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

/// Print the one JSON object a failing CLI command owes its caller, then exit.
///
/// Before this, `main` returned `anyhow::Result` and any `?` error went only to
/// stderr (`Error: ...`) with an EMPTY stdout - directly violating the promise
/// every agent-facing doc makes ("every command prints one JSON object on
/// stdout, so the caller can always json.loads it").
fn fail_json(message: &str, code: i32) -> ! {
    use std::io::Write;
    let obj = serde_json::json!({ "ok": false, "error": message });
    println!("{}", obj);
    let _ = std::io::stdout().flush();
    std::process::exit(code);
}

fn main() {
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
    //
    // try_parse (not parse): an argument error is also an error a machine
    // caller must be able to parse, so it is reported as JSON on stdout like
    // every other failure. --help / --version stay human-readable.
    let cli = match cli::Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            use clap::error::ErrorKind;
            match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                    let _ = e.print();
                    std::process::exit(0);
                }
                ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
                    // No subcommand is a usage error, not a help request: machine
                    // callers still expect the single JSON object on stdout.
                    fail_json("missing subcommand; run `hauler --help` for usage", 2);
                }
                _ => {
                    let msg = e.render().to_string();
                    fail_json(msg.trim(), e.exit_code());
                }
            }
        }
    };
    let work_dir = std::path::PathBuf::from(&cli.dir);

    // MCP server owns its own runtime and stdio transport. Stdout is the
    // protocol channel here: never write JSON error objects to it.
    if matches!(&cli.command, cli::Commands::Mcp {}) {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("hauler mcp: {}", e);
                std::process::exit(1);
            }
        };
        if let Err(e) = rt.block_on(mcp_server::serve(work_dir)) {
            eprintln!("hauler mcp: {:#}", e);
            std::process::exit(1);
        }
        return;
    }

    // GUI mode (feature-gated): eframe owns a native event loop and must run on
    // the process main thread.
    #[cfg(feature = "gui")]
    if matches!(&cli.command, cli::Commands::Gui {}) {
        let rt = match tokio::runtime::Runtime::new() {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("hauler gui: {}", e);
                std::process::exit(1);
            }
        };
        let _guard = rt.enter(); // let the GUI's Handle::current() work
        if let Err(e) = gui::run(work_dir) {
            eprintln!("hauler gui: {:#}", e);
            std::process::exit(1);
        }
        return;
    }

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => fail_json(&format!("{:#}", e), 1),
    };
    if let Err(e) = rt.block_on(cli.run()) {
        // `{:#}` prints the whole context chain on one line: agents read this
        // string, they do not see stderr.
        fail_json(&format!("{:#}", e), 1);
    }
}
