//! RelayOrb: one gateway for AI models, tools and agents, and a recorder for MCP servers.
//!
//! Wrap any stdio MCP server to record every message between an agent and its tools,
//! then inspect, replay, or regression-check those sessions.

mod check;
mod diff;
mod gateway;
mod message;
mod record;
mod replay;
mod show;
mod spawn;
mod store;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "relayorb",
    version,
    about = "One gateway for AI models, tools and agents, and a recorder for MCP servers.",
    after_help = "Examples:\n  relayorb start                                      set up a gateway and run it\n  relayorb dashboard                                  open its dashboard, signed in\n  relayorb claude --daily-usd 5                       Claude Code under a budget\n  relayorb gateway key create alice --daily-usd 5     a key for a person or an app\n  relayorb gateway import litellm config.yaml         convert a LiteLLM setup\n  relayorb record --name fs -- SERVER_COMMAND         record an MCP server\n\nDocs: https://relayorb.com/docs"
)]
struct Cli {
    /// Database path [defaults: ~/.relayorb/gateway.db or ~/.relayorb/recordings.db]
    #[arg(long, global = true, env = "RELAYORB_DB", hide_env_values = true)]
    db: Option<PathBuf>,

    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
// Read once from the command line, so the size doesn't matter.
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// Set up a gateway from the provider keys on this machine, and run it
    Start {
        /// Written if it doesn't exist [default: ./relayorb.json if it's there, or
        /// ~/.relayorb/relayorb.json]
        #[arg(long, env = "RELAYORB_CONFIG")]
        config: Option<PathBuf>,
        /// Keep it running in the background
        #[arg(long, short)]
        background: bool,
        #[command(flatten)]
        options: gateway::Start,
    },
    /// Open the dashboard of the gateway on this machine, signed in
    Dashboard {
        /// The gateway's config [default: the one that `relayorb start` uses]
        #[arg(long, env = "RELAYORB_CONFIG")]
        config: Option<PathBuf>,
        /// Only print the link
        #[arg(long)]
        no_open: bool,
    },
    /// Stop the gateway on this machine
    Stop,
    /// Run Claude Code through the gateway, with a budget of its own
    Claude(Tool),
    /// Run Codex through the gateway, with a budget of its own
    Codex(Tool),
    /// Run and inspect the gateway: keys, teams, prices, usage, imports
    Gateway(gateway::Command),
    /// Run an MCP server and record everything that passes between it and the agent
    Record {
        /// Label for this recording
        #[arg(long)]
        name: Option<String>,
        /// The MCP server command, after `--`
        #[arg(last = true, required = true, value_name = "SERVER_COMMAND")]
        command: Vec<String>,
    },
    /// List recorded sessions, newest first
    #[command(alias = "ls")]
    List {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show what happened in a session: every call, its latency, and its outcome
    Show {
        /// Session name (name~1 = the run before the newest), id or prefix, or a session JSON file
        session: String,
        /// Print machine-readable JSON instead
        #[arg(long)]
        json: bool,
    },
    /// Save a session as a JSON file (e.g. a test fixture to commit)
    Export {
        /// Session name or id (or unique prefix)
        session: String,
        /// Output file [default: stdout]
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Pretend to be the MCP server, answering from a recording (no real tools needed)
    Replay {
        /// Session name (name~1 = the run before the newest), id or prefix, or a session JSON file
        session: String,
    },
    /// Re-send recorded calls to a live MCP server and report any answer that changed
    Check {
        /// Session name (name~1 = the run before the newest), id or prefix, or a session JSON file
        session: String,
        /// Seconds to wait for each answer
        #[arg(long, default_value_t = 30)]
        timeout: u64,
        /// Ignore this JSON key wherever it appears (repeatable), e.g. --ignore-key timestamp
        #[arg(long = "ignore-key", value_name = "KEY")]
        ignore_keys: Vec<String>,
        /// The MCP server command, after `--`
        #[arg(last = true, required = true, value_name = "SERVER_COMMAND")]
        command: Vec<String>,
    },
    /// Compare two runs and show the first tool call where they diverge
    Diff {
        /// Run A: session name (name~1 = the run before the newest), id, or JSON file
        a: String,
        /// Run B: session name, id, or JSON file
        b: String,
        /// Ignore this JSON key wherever it appears in answers (repeatable)
        #[arg(long = "ignore-key", value_name = "KEY")]
        ignore_keys: Vec<String>,
        /// List every difference, not just the first
        #[arg(long)]
        all: bool,
        /// Print machine-readable JSON (e.g. to group many failed runs by first divergence)
        #[arg(long)]
        json: bool,
    },
    /// Delete a recorded session
    #[command(alias = "rm")]
    Delete {
        /// Session name or id (or unique prefix)
        session: String,
    },
}

#[derive(clap::Args)]
struct Tool {
    /// The gateway's config [default: the one that `relayorb start` uses]
    #[arg(long, env = "RELAYORB_CONFIG")]
    config: Option<PathBuf>,
    /// Use a gateway that runs elsewhere, such as https://ai.example.com, with your key there in
    /// RELAYORB_KEY
    #[arg(long, value_name = "URL", conflicts_with = "daily_usd")]
    gateway: Option<String>,
    /// Daily budget for the tool's key, in dollars. It stays until you give another [default: 20]
    #[arg(long, value_parser = gateway::parse_usd)]
    daily_usd: Option<i64>,
    /// Passed on to the tool, such as --model NAME for any model of the gateway
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

fn main() {
    // `relayorb gateway usage | head` closes the pipe early, which isn't worth a message.
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let text = info.payload().downcast_ref::<String>();
        if text.is_some_and(|text| text.starts_with("failed printing to stdout")) {
            std::process::exit(0);
        }
        report(info);
    }));
    // Windows gives the first thread 1 MB of stack, which the commands can outgrow.
    let main = std::thread::Builder::new()
        .name("main".to_owned())
        .stack_size(8 * 1024 * 1024)
        .spawn(start)
        .expect("a thread");
    if main.join().is_err() {
        std::process::exit(101);
    }
}

fn start() {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = match runtime.block_on(run(cli)) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("relayorb: {err:#}");
            2
        }
    };
    // Exit directly: a blocked read on our stdin would otherwise keep the runtime alive.
    std::process::exit(code);
}

async fn run(mut cli: Cli) -> Result<i32> {
    // A database address holds a password, so containers get it as a file.
    if let (None, Some(path)) = (&cli.db, std::env::var_os("RELAYORB_DB_FILE")) {
        let text = std::fs::read_to_string(path).context("read RELAYORB_DB_FILE")?;
        cli.db = Some(text.trim().into());
    }
    let ledger = cli
        .db
        .clone()
        .unwrap_or_else(|| store::default_db_path().with_file_name("gateway.db"));
    let launch = |tool, options: Tool| gateway::launch::Launch {
        tool,
        config: options.config,
        gateway: options.gateway,
        daily: options.daily_usd,
        args: options.args,
    };
    let db = cli.db.unwrap_or_else(store::default_db_path);
    match cli.command {
        Cmd::Gateway(command) => gateway::run(command, ledger).await.map(|()| 0),
        Cmd::Start {
            config,
            background,
            options,
        } => {
            let config = gateway::start::config_path(config);
            gateway::start(config, options, background, &ledger)
                .await
                .map(|()| 0)
        }
        Cmd::Dashboard { config, no_open } => {
            let config = gateway::start::config_path(config);
            gateway::start::dashboard(&config, &ledger, !no_open)
                .await
                .map(|()| 0)
        }
        Cmd::Stop => gateway::start::stop(&ledger).await.map(|()| 0),
        Cmd::Claude(options) => {
            gateway::launch::run(launch(gateway::launch::Tool::Claude, options), &ledger).await
        }
        Cmd::Codex(options) => {
            gateway::launch::run(launch(gateway::launch::Tool::Codex, options), &ledger).await
        }
        Cmd::Record { name, command } => record::run(&db, name, command).await,
        Cmd::List { limit } => show::list(&db, limit).map(|_| 0),
        Cmd::Show { session, json } => {
            show::show(&store::load_session(&db, &session)?, json).map(|_| 0)
        }
        Cmd::Export { session, output } => {
            let session = store::Store::open(&db)?.load(&session)?;
            show::export(&session, output.as_deref()).map(|_| 0)
        }
        Cmd::Replay { session } => replay::run(store::load_session(&db, &session)?).await,
        Cmd::Check {
            session,
            timeout,
            ignore_keys,
            command,
        } => {
            let opts = check::Options {
                timeout: Duration::from_secs(timeout),
                ignore_keys,
            };
            check::run(store::load_session(&db, &session)?, command, opts).await
        }
        Cmd::Diff {
            a,
            b,
            ignore_keys,
            all,
            json,
        } => diff::run(
            store::load_session(&db, &a)?,
            store::load_session(&db, &b)?,
            diff::Options {
                ignore_keys,
                all,
                json,
            },
        ),
        Cmd::Delete { session } => {
            let store = store::Store::open(&db)?;
            let id = store.resolve_id(&session)?;
            store.delete(&id)?;
            println!("deleted session {}", &id[..8.min(id.len())]);
            Ok(0)
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    #[test]
    fn the_command_line_is_well_defined() {
        super::Cli::command().debug_assert();
    }
}
