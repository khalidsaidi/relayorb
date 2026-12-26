//! `relayorb claude` and `relayorb codex`: run those tools through the gateway, with a key of
//! their own. Nothing in the tools' own settings changes.

use std::{
    io::Write,
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, ensure, Context, Result};

use super::{
    config::{self, Config, Wire},
    ledger::Ledger,
    live,
    start::{self, Answer},
};
use crate::spawn;

#[derive(Clone, Copy, PartialEq)]
pub enum Tool {
    Claude,
    Codex,
}

impl Tool {
    fn title(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
        }
    }

    fn program(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    fn install(self) -> &'static str {
        match self {
            Self::Claude => "npm install -g @anthropic-ai/claude-code",
            Self::Codex => "npm install -g @openai/codex",
        }
    }

    /// The key's name in the gateway, and the variable that holds it.
    fn key(self) -> (&'static str, &'static str) {
        match self {
            Self::Claude => ("claude-code", "RELAYORB_KEY_CLAUDE_CODE"),
            Self::Codex => ("codex", "RELAYORB_KEY_CODEX"),
        }
    }

    /// Whether the gateway has a model that this tool can use.
    fn served_by(self, config: &Config) -> bool {
        config.routes.values().any(|route| match self {
            Self::Claude => route.wire() == Wire::Anthropic,
            Self::Codex => route.supports(config::Api::Responses),
        })
    }

    fn needs(self) -> &'static str {
        match self {
            Self::Claude => "Claude models. Set ANTHROPIC_API_KEY",
            Self::Codex => "models with the Responses API. Set OPENAI_API_KEY",
        }
    }
}

pub struct Launch {
    pub tool: Tool,
    pub config: Option<PathBuf>,
    pub daily: Option<i64>,
    pub args: Vec<String>,
}

pub async fn run(launch: Launch, db: &Path) -> Result<i32> {
    let tool = launch.tool;
    let path = start::config_path(launch.config);
    let daily = launch.daily.unwrap_or(20_000_000);
    if !path.exists() {
        eprintln!("Setting up RelayOrb with the keys on this machine:\n");
        start::set_up(&path, db, true, true, daily).await?;
    }
    let config = Config::read_with(&path, None, false)?;
    let ledger = Ledger::open(db)?;
    let all = live::config(&config, &ledger)?;
    if !tool.served_by(&all) {
        bail!(
            "{} needs {}, then add the provider in the dashboard, or delete {} and run this again \
             to set up from scratch",
            tool.title(),
            tool.needs(),
            path.display()
        );
    }
    let key = own_key(tool, &path, &all, &ledger, launch.daily)?;
    let address = start::running_at(db).unwrap_or(config.listen);
    match start::ask(address).await {
        Answer::Gateway => {}
        Answer::Another => return Err(start::port_taken(address)),
        Answer::Nothing => {
            start::in_background(&path, db, address, &[]).await?;
            eprintln!(
                "Started RelayOrb in the background. Stop it with: {} stop",
                start::command()
            );
        }
    }
    if tool == Tool::Claude {
        claude_settings(&path, address, &key, &launch.args)?;
    }
    let status = command(tool, &path, address, &key, &launch.args).status();
    let status = match status {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "{} isn't installed. Install it with: {}",
            tool.title(),
            tool.install()
        ),
        status => status.with_context(|| format!("run {}", tool.program()))?,
    };
    if let Ok(line) = start::left_today(&ledger, tool.key().0) {
        eprintln!("{line}");
    }
    Ok(status.code().unwrap_or(1))
}

/// The tool's key: the one it had, or a new one.
fn own_key(
    tool: Tool,
    path: &Path,
    config: &Config,
    ledger: &Ledger,
    daily: Option<i64>,
) -> Result<String> {
    let (name, variable) = tool.key();
    if let Some(key) = config::variable(variable) {
        if ledger.authenticate(&config::digest(&key))?.is_some() {
            if daily.is_some() {
                eprintln!(
                    "{} has a key already. Change its budget with: {} gateway key update {name} \
                     --daily-usd AMOUNT",
                    tool.title(),
                    start::command()
                );
            }
            return Ok(key);
        }
    }
    // Names of revoked keys stay taken.
    let taken: Vec<String> = ledger.keys()?.into_iter().map(|key| key.name).collect();
    if taken.iter().any(|other| other == name) {
        bail!(
            "the key {name} was revoked or made elsewhere. Make it usable again with:\n\n  \
             {} gateway key rotate {name}\n\nand put the new one in {} as {variable}",
            start::command(),
            path.with_extension("env").display()
        );
    }
    let daily = daily.unwrap_or(20_000_000);
    let key = start::new_key(config, ledger, name, daily)?;
    start::remember(path, &[(variable, &key)])?;
    eprintln!(
        "{} has its own key, {name}, with {} a day. Change it with: {} gateway key update {name} \
         --daily-usd AMOUNT",
        tool.title(),
        super::short_usd(daily),
        start::command()
    );
    Ok(key)
}

/// These send Claude Code's requests around the gateway.
const OTHER_WAYS: [&str; 7] = [
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_GATEWAY",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_VERTEX",
];

fn settings_file(config: &Path) -> PathBuf {
    config.with_extension("claude.json")
}

/// What a user's own Claude Code settings say about servers and keys wins over the environment.
/// Only settings named on the command line win over those.
fn claude_settings(config: &Path, address: SocketAddr, key: &str, args: &[String]) -> Result<()> {
    ensure!(
        !args.iter().any(|arg| arg.starts_with("--settings")),
        "relayorb claude needs --settings for itself, to send everything through the gateway. Put \
         yours in .claude/settings.local.json"
    );
    let mut variables = serde_json::Map::new();
    let at = format!("http://{}", start::reachable(address));
    variables.insert("ANTHROPIC_BASE_URL".into(), at.into());
    variables.insert("ANTHROPIC_AUTH_TOKEN".into(), key.into());
    for name in OTHER_WAYS.iter().chain(&["ANTHROPIC_API_KEY"]) {
        variables.insert((*name).into(), "".into());
    }
    let path = settings_file(config);
    let _ = std::fs::remove_file(&path);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(&path)
        .with_context(|| format!("write {}", path.display()))?;
    let settings = serde_json::json!({ "env": variables });
    Ok(file.write_all(settings.to_string().as_bytes())?)
}

fn command(tool: Tool, config: &Path, address: SocketAddr, key: &str, args: &[String]) -> Command {
    let at = format!("http://{}", start::reachable(address));
    let mut command = Command::new(spawn::program(tool.program()));
    match tool {
        Tool::Claude => {
            command
                .env("ANTHROPIC_BASE_URL", at)
                .env("ANTHROPIC_AUTH_TOKEN", key)
                // Claude Code would ask which of the two to use, or go around the gateway.
                .env_remove("ANTHROPIC_API_KEY")
                .arg("--settings")
                .arg(settings_file(config));
            for name in OTHER_WAYS {
                command.env_remove(name);
            }
        }
        Tool::Codex => {
            let provider = format!(
                "model_providers.relayorb={{name=\"RelayOrb\",base_url=\"{at}/v1\",\
                 env_key=\"RELAYORB_KEY\",wire_api=\"responses\",\
                 supports_standalone_web_search=true}}"
            );
            command.env("RELAYORB_KEY", key).args([
                "-c",
                "model_provider=\"relayorb\"",
                "-c",
                &provider,
            ]);
        }
    }
    command.args(args);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_get_the_gateway_and_their_own_key_without_the_providers() {
        let address = "0.0.0.0:9000".parse().unwrap();
        let config = Path::new("/c/relayorb.json");
        let args = ["-p".to_owned(), "hi".to_owned()];
        let claude = command(Tool::Claude, config, address, "rk-1", &args);
        let variables: Vec<_> = claude.get_envs().collect();
        let set = |name: &str| {
            let (_, value) = variables.iter().find(|(key, _)| *key == name).unwrap();
            value.map(|value| value.to_str().unwrap().to_owned())
        };
        assert_eq!(set("ANTHROPIC_BASE_URL").unwrap(), "http://127.0.0.1:9000");
        assert_eq!(set("ANTHROPIC_AUTH_TOKEN").unwrap(), "rk-1");
        assert_eq!(set("ANTHROPIC_API_KEY"), None);
        assert_eq!(
            claude.get_args().collect::<Vec<_>>(),
            ["--settings", "/c/relayorb.claude.json", "-p", "hi"]
        );
        let codex = command(Tool::Codex, config, address, "rk-2", &args);
        let text = format!("{:?}", codex.get_args().collect::<Vec<_>>());
        assert!(text.contains("http://127.0.0.1:9000/v1") && !text.contains("rk-2"));
    }
}
