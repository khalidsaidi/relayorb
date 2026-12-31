//! `relayorb claude` and `relayorb codex`: run those tools through the gateway, with a key of
//! their own. Nothing in the tools' own settings changes.

use std::{
    collections::BTreeMap,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{bail, ensure, Context, Result};

use super::{
    admin,
    config::{self, App, Config, Route, Wire},
    ledger::Ledger,
    live, manage,
    prices::{List, Priced},
    start::{self, Answer},
    translate,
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

    /// Whether the gateway has the models that this tool asks for by itself.
    fn has_own(self, config: &Config) -> bool {
        config.routes.iter().any(|(name, route)| {
            let speaks = match self {
                Self::Claude => route.wire() == Wire::Anthropic,
                Self::Codex => translate::is_openai(route),
            };
            speaks && (self.would_ask_for(name) || self.would_ask_for(&route.model))
        })
    }

    /// Whether a name is like those that the tool asks for by itself, such as `claude-opus-5` or
    /// `gpt-6-luna`. A cloud's or an admin's own names aren't.
    fn would_ask_for(self, name: &str) -> bool {
        match self {
            Self::Claude => name.strip_prefix("claude-").is_some_and(|rest| {
                let mut families = ["fable", "opus", "sonnet", "haiku"].iter();
                families.any(|family| rest.starts_with(family)) || rest.starts_with('3')
            }),
            Self::Codex => name
                .strip_prefix("gpt-")
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())),
        }
    }
}

pub struct Launch {
    pub tool: Tool,
    pub config: Option<PathBuf>,
    /// The address of a gateway on another machine.
    pub gateway: Option<String>,
    pub daily: Option<i64>,
    pub args: Vec<String>,
}

pub async fn run(launch: Launch, db: &Path) -> Result<i32> {
    let tool = launch.tool;
    if let Some(gateway) = &launch.gateway {
        return run_elsewhere(tool, gateway, &launch.args).await;
    }
    let path = start::config_path(launch.config);
    if !path.exists() {
        eprintln!("Setting up RelayOrb with the keys on this machine:\n");
        start::set_up(&path, db, true, true, None).await?;
    } else if start::running_at(db).is_none() {
        start::fill(&path, db, true).await?;
    }
    let config = Config::read_with(&path, None, false)?;
    let ledger = Ledger::open(db)?;
    let mut address = start::running_at(db).unwrap_or(config.listen);
    let read = || -> Result<_> {
        let all = live::config(&config, &ledger)?;
        let list = List::current(&ledger, Some(&all))?;
        let priced = Priced::load(&all, &ledger)?;
        let lineup = Lineup::choose(&priced, &list);
        Ok(lineup.map(|lineup| (all, priced, lineup)))
    };
    let (all, priced, lineup) = match read()? {
        Some(found) => found,
        None => {
            // A script would leave a gateway behind, and a link in its log.
            ensure!(
                std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
                "{} needs a chat model. Set a provider's key, such as ANTHROPIC_API_KEY, or \
                 connect a provider with: {} dashboard",
                tool.title(),
                start::command()
            );
            address = start::serve_if_needed(&path, db, address).await?;
            eprintln!(
                "\n{} needs a model. Connect a provider in the dashboard.\n",
                tool.title()
            );
            start::show_dashboard(&ledger, db, address, true).await?;
            wait_for_model(tool, read).await?
        }
    };
    let models = Models::new(tool, &all, &priced, lineup, &launch.args);
    let key = own_key(tool, &path, &all, &ledger, launch.daily)?;
    match start::ask(address).await {
        Answer::Gateway => {}
        Answer::Another => return Err(start::port_taken(address)),
        Answer::Nothing => {
            start::in_background(&path, db, address, &[]).await?;
            eprintln!(
                "Started RelayOrb in the background. Stop it with: {} stop",
                start::command()
            );
            if config.admin_key_env.is_some() {
                eprintln!(
                    "Dashboard: http://{}/admin, with the {} in {}",
                    start::reachable(address),
                    start::ADMIN_KEY,
                    path.with_extension("env").display()
                );
            }
        }
    }
    let at = format!("http://{}", start::reachable(address));
    let status = start_tool(tool, &at, &key, &models, &launch.args).await?;
    if let Ok(line) = start::left_today(&ledger, tool.key().0) {
        eprintln!("{line}");
    }
    Ok(status)
}

/// Waits until someone has connected a provider in the dashboard.
async fn wait_for_model<T>(tool: Tool, read: impl Fn() -> Result<Option<T>>) -> Result<T> {
    eprintln!("\n{} starts by itself after that.", tool.title());
    for _ in 0..900 {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        if let Some(found) = read()? {
            return Ok(found);
        }
    }
    bail!(
        "no provider was connected. Run `{} {}` when you have a key",
        start::command(),
        tool.program()
    )
}

/// A model as `/v1/models` lists it.
#[derive(serde::Deserialize)]
struct Listed {
    id: String,
    /// The API that the model speaks by itself.
    #[serde(default)]
    native_api: Option<String>,
    /// The provider. Older gateways say only this.
    #[serde(default)]
    owned_by: String,
    #[serde(default)]
    context_tokens: Option<u32>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    prices: serde_json::Value,
}

/// Runs the tool with a gateway on another machine, which knows the user by their key.
async fn run_elsewhere(tool: Tool, gateway: &str, args: &[String]) -> Result<i32> {
    #[derive(serde::Deserialize)]
    struct List {
        data: Vec<Listed>,
        /// Whether requests can also name models that aren't in the list.
        #[serde(default)]
        has_other_names: bool,
        #[serde(default)]
        web_search: bool,
    }
    let at = gateway.trim_end_matches('/').trim_end_matches("/v1");
    let url = reqwest::Url::parse(at).ok();
    ensure!(
        url.is_some_and(|url| matches!(url.scheme(), "http" | "https") && url.query().is_none()),
        "--gateway needs an address, such as https://ai.example.com"
    );
    let key = config::variable("RELAYORB_KEY").context(
        "set RELAYORB_KEY to your key for that gateway. You can make one in its dashboard, under \
         Keys",
    )?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()?;
    let answer = client
        .get(format!("{at}/v1/models"))
        .bearer_auth(&key)
        .send()
        .await
        .with_context(|| format!("no gateway answers at {at}"))?;
    ensure!(
        answer.status() != reqwest::StatusCode::UNAUTHORIZED,
        "the gateway at {at} doesn't know the key in RELAYORB_KEY"
    );
    let list: List = answer
        .error_for_status()?
        .json()
        .await
        .with_context(|| format!("{at} didn't list its models as RelayOrb does"))?;
    let mut models = Models::elsewhere(tool, list.data, list.has_other_names, args)?;
    models.searches = list.web_search;
    start_tool(tool, at, &key, &models, args).await
}

/// Starts the tool and waits until it ends.
async fn start_tool(
    tool: Tool,
    at: &str,
    key: &str,
    models: &Models,
    args: &[String],
) -> Result<i32> {
    if let Some(line) = models.explain(tool) {
        eprintln!("{line}");
    }
    let settings = match tool {
        Tool::Claude => {
            ensure!(
                !args.iter().any(|arg| arg.starts_with("--settings")),
                "relayorb claude needs --settings for itself, to send everything through the \
                 gateway. Put yours in .claude/settings.local.json"
            );
            let folder = start::usual_config().with_file_name("sessions");
            let variables = claude_variables(at, key, models);
            Some(Settings::write(&folder, &variables)?)
        }
        Tool::Codex => None,
    };
    let status = wait(command(tool, settings.as_ref(), at, key, models, args)).await;
    drop(settings);
    let status = match status {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => bail!(
            "{} isn't installed. Install it with: {}",
            tool.title(),
            tool.install()
        ),
        status => status.with_context(|| format!("run {}", tool.program()))?,
    };
    Ok(status.code().unwrap_or(1))
}

/// Waits for the tool. This process outlives a Ctrl-C or a closed terminal, so that it can clean
/// up. The terminal sends those to the tool as well, but not a request to stop this process.
async fn wait(command: Command) -> std::io::Result<std::process::ExitStatus> {
    let mut child = tokio::process::Command::from(command).spawn()?;
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        // After the start, so that the tool still ignores what this process was told to ignore.
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hang_up = signal(SignalKind::hangup())?;
        loop {
            tokio::select! {
                status = child.wait() => return status,
                _ = interrupt.recv() => {}
                _ = hang_up.recv() => {}
                _ = terminate.recv() => {
                    if let Some(id) = child.id() {
                        send_signal(libc::SIGTERM, id);
                    }
                    let patience = std::time::Duration::from_secs(10);
                    return match tokio::time::timeout(patience, child.wait()).await {
                        Ok(status) => status,
                        Err(_) => {
                            child.start_kill()?;
                            child.wait().await
                        }
                    };
                }
            }
        }
    }
    #[cfg(not(unix))]
    loop {
        tokio::select! {
            status = child.wait() => return status,
            _ = tokio::signal::ctrl_c() => {}
        }
    }
}

/// Sends a signal, and tells whether there is such a process. Signal 0 only asks.
#[cfg(unix)]
fn send_signal(signal: i32, process: u32) -> bool {
    let Ok(process) = libc::pid_t::try_from(process) else {
        return false;
    };
    // SAFETY: `kill` takes two numbers and touches no memory of this program.
    let sent = unsafe { libc::kill(process, signal) };
    sent == 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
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
            if let Some(amount) = daily {
                admin::update_key(
                    config,
                    ledger,
                    &manage::TERMINAL,
                    name,
                    true,
                    move |mut app| {
                        app.daily_budget_micros = daily;
                        Ok(app)
                    },
                )?;
                eprintln!(
                    "The key {name} may now spend {} a day",
                    super::short_usd(amount)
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

const MODEL_SETTINGS: [&str; 7] = [
    "ANTHROPIC_MODEL",
    "ANTHROPIC_DEFAULT_FABLE_MODEL",
    "ANTHROPIC_DEFAULT_OPUS_MODEL",
    "ANTHROPIC_DEFAULT_SONNET_MODEL",
    "ANTHROPIC_DEFAULT_HAIKU_MODEL",
    "ANTHROPIC_SMALL_FAST_MODEL",
    "CLAUDE_CODE_SUBAGENT_MODEL",
];

/// What a user's own Claude Code settings say about servers and keys wins over the environment,
/// and only a file named on the command line wins over those. It's gone when the tool ends.
struct Settings(PathBuf);

impl Settings {
    fn write(folder: &Path, variables: &BTreeMap<String, String>) -> Result<Self> {
        // It holds a key, so it doesn't go next to a config that may be in a project.
        std::fs::create_dir_all(folder)?;
        for old in std::fs::read_dir(folder)?.flatten() {
            // Left by a process that was killed.
            let name = old.file_name().to_string_lossy().into_owned();
            let process = name.strip_prefix("claude-");
            let process = process.and_then(|name| name.strip_suffix(".json")?.parse().ok());
            #[cfg(unix)]
            let is_left = process.is_some_and(|process| process > 0 && !send_signal(0, process));
            #[cfg(not(unix))]
            let is_left = {
                let _: Option<u32> = process;
                let changed = old.metadata().and_then(|data| data.modified());
                let age = changed.ok().and_then(|time| time.elapsed().ok());
                age.is_some_and(|age| age.as_secs() > 90 * 86_400)
            };
            if is_left {
                let _ = std::fs::remove_file(old.path());
            }
        }
        let path = folder.join(format!("claude-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options
            .open(&path)
            .with_context(|| format!("write {}", path.display()))?;
        let written = Self(path);
        let settings = serde_json::json!({ "env": variables });
        file.write_all(settings.to_string().as_bytes())?;
        Ok(written)
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn claude_variables(at: &str, key: &str, models: &Models) -> BTreeMap<String, String> {
    let mut all = BTreeMap::new();
    let mut set = |name: &str, value: String| {
        all.insert(name.to_owned(), value);
    };
    set("ANTHROPIC_BASE_URL", at.to_owned());
    set("ANTHROPIC_AUTH_TOKEN", key.to_owned());
    // Claude Code would ask which of the two keys to use, or go around the gateway.
    for name in OTHER_WAYS.iter().chain(&["ANTHROPIC_API_KEY"]) {
        set(name, String::new());
    }
    for name in &models.unknown {
        set(name, String::new());
    }
    if let Some(lineup) = &models.lineup {
        if !models.chosen {
            set("ANTHROPIC_MODEL", lineup.opus.clone());
        }
        set("ANTHROPIC_DEFAULT_FABLE_MODEL", lineup.fable.clone());
        set("ANTHROPIC_DEFAULT_OPUS_MODEL", lineup.opus.clone());
        set("ANTHROPIC_DEFAULT_SONNET_MODEL", lineup.sonnet.clone());
        set("ANTHROPIC_DEFAULT_HAIKU_MODEL", lineup.haiku.clone());
    }
    // Claude Code assumes a million tokens for a model it doesn't know, and asks for answers of
    // 32,000.
    if let Some(tokens) = models.context_tokens {
        set("CLAUDE_CODE_MAX_CONTEXT_TOKENS", tokens.to_string());
    }
    if let Some(tokens) = models.max_output_tokens.filter(|most| *most < 32_000) {
        set("CLAUDE_CODE_MAX_OUTPUT_TOKENS", tokens.to_string());
    }
    all
}

/// Routes that can stand in for the models that Claude Code and Codex know, the best first. The
/// names are those of Claude's lineup.
#[derive(Clone, Debug, Default, PartialEq)]
struct Lineup {
    fable: String,
    opus: String,
    sonnet: String,
    haiku: String,
}

/// Whose models to use first, when none is in a lineup that the price list knows.
const PREFERRED: [&str; 6] = ["gemini", "xai", "deepseek", "moonshot", "mistral", "groq"];
/// Both tools send more than this before they start.
const SMALLEST_CONTEXT: u32 = 32_000;

impl Lineup {
    fn choose(priced: &Priced, list: &List) -> Option<Self> {
        let routes: Vec<(&String, &Route)> = priced
            .routes
            .iter()
            .filter_map(|(name, route)| Some((name, route.as_ref().ok()?)))
            .filter(|(_, route)| {
                route.context_tokens >= SMALLEST_CONTEXT
                    && route.max_output_tokens > 1
                    && !["guard", "embed", "transcribe", "image"]
                        .iter()
                        .any(|kind| route.model.contains(kind))
            })
            .collect();
        // Clouds and resellers have the same models under longer names.
        let plain = |name: &str| name.to_ascii_lowercase().replace('.', "-");
        for provider in ["anthropic", "openai"] {
            let known = list.providers.get(provider);
            let known = known.map_or(&[][..], |provider| &provider.quickstart);
            let find = |place: usize| {
                let wanted = plain(known.get(place)?);
                let mut same = routes.iter().filter(|(_, route)| {
                    let model = plain(&route.model);
                    model
                        .strip_suffix(&wanted)
                        .is_some_and(|start| start.is_empty() || start.ends_with(['/', '-']))
                });
                same.next().map(|(name, _)| (*name).clone())
            };
            let [fable, opus, sonnet, haiku] = [0, 1, 2, 3].map(find);
            let first = opus.clone().or(sonnet.clone()).or(fable.clone());
            if let Some(main) = first.or(haiku.clone()) {
                let sonnet = sonnet.unwrap_or_else(|| main.clone());
                return Some(Self {
                    fable: fable.unwrap_or_else(|| main.clone()),
                    haiku: haiku.unwrap_or_else(|| sonnet.clone()),
                    opus: main,
                    sonnet,
                });
            }
        }
        let rank = |route: &Route| {
            let name = route.provider.name();
            let place = PREFERRED.iter().position(|preferred| *preferred == name);
            (route.is_local(), place.unwrap_or(PREFERRED.len()), name)
        };
        let best = routes.iter().map(|(_, route)| rank(route)).min()?;
        // Within one provider, the price says how capable a model is.
        let mut own: Vec<_> = routes
            .into_iter()
            .filter(|(_, route)| rank(route) == best)
            .map(|(name, route)| (route.prices.output_micros_per_million, name))
            .collect();
        own.sort();
        let (small, main) = (own.first()?, own.last()?);
        let is_cheaper = small.0 < main.0;
        let main = main.1.clone();
        let small = if is_cheaper {
            small.1.clone()
        } else {
            main.clone()
        };
        Some(Self {
            fable: main.clone(),
            opus: main.clone(),
            sonnet: main,
            haiku: small,
        })
    }
}

/// What a tool has to be told about the models it will use.
#[derive(Default)]
struct Models {
    /// Set when the gateway has none of the models that the tool asks for by itself.
    lineup: Option<Lineup>,
    /// Whether the gateway can search the web for models that can't.
    searches: bool,
    /// Whether the user chose the model.
    chosen: bool,
    /// Claude Code's own settings that name a model which this gateway doesn't have.
    unknown: Vec<&'static str>,
    /// The limits of a model that the tool may not know.
    context_tokens: Option<u32>,
    max_output_tokens: Option<u32>,
}

impl Models {
    fn new(tool: Tool, config: &Config, priced: &Priced, lineup: Lineup, args: &[String]) -> Self {
        let everything = App {
            allowed_routes: vec!["*".to_owned()],
            ..App::default()
        };
        let lineup = (!tool.has_own(config)).then_some(lineup);
        let mut named = named_model(tool, args);
        if named.is_none() && tool == Tool::Claude {
            // A setting from elsewhere counts only if this gateway has the model.
            named = std::env::var("ANTHROPIC_MODEL")
                .ok()
                .filter(|name| config.target(&everything, name).is_some());
        }
        let main = main_model(tool, named.as_ref(), lineup.as_ref());
        let target = config.target(&everything, main);
        let route = target
            .and_then(|target| target.primary.first().map(|(name, _)| (*name).to_owned()))
            .and_then(|name| priced.routes.get(&name)?.as_ref().ok());
        let is_known = |route: &Route| match tool {
            Tool::Claude => route.wire() == Wire::Anthropic,
            Tool::Codex => translate::is_openai(route),
        };
        // A local server's own limit is unknown here, unless the config says it.
        let route = route.filter(|route| {
            !is_known(route)
                && (!route.has_no_limits() || route.settings().context_tokens.is_some())
        });
        let unknown = unknown_settings(tool, |name| config.target(&everything, name).is_some());
        Self {
            unknown,
            lineup,
            searches: config
                .mcp_servers
                .values()
                .any(|server| server.search.is_some()),
            chosen: named.is_some(),
            context_tokens: route.map(|route| route.context_tokens),
            max_output_tokens: route.map(|route| route.max_output_tokens),
        }
    }

    /// The same for a gateway on another machine, from its own list.
    fn elsewhere(
        tool: Tool,
        listed: Vec<Listed>,
        has_other_names: bool,
        args: &[String],
    ) -> Result<Self> {
        let (own_api, maker) = match tool {
            Tool::Claude => ("messages", "anthropic"),
            Tool::Codex => ("responses", "openai"),
        };
        let is_native = |model: &Listed| match &model.native_api {
            Some(api) => api == own_api,
            None => model.owned_by == maker,
        };
        let has = |name: &str| has_other_names || listed.iter().any(|model| model.id == name);
        let mut chosen = named_model(tool, args);
        if chosen.is_none() && tool == Tool::Claude {
            chosen = std::env::var("ANTHROPIC_MODEL")
                .ok()
                .filter(|name| has(name));
        }
        let has_own = listed
            .iter()
            .any(|model| is_native(model) && (has_other_names || tool.would_ask_for(&model.id)));
        let price = |model: &&Listed| model.prices["output_micros_per_million"].as_i64();
        let fits = |model: &&Listed| {
            model
                .context_tokens
                .is_some_and(|most| most >= SMALLEST_CONTEXT)
                && model.max_output_tokens.is_some_and(|most| most > 1)
                && !model.id.contains('*')
        };
        // The maker's own models under other names come first.
        let any_native = listed.iter().filter(fits).any(is_native);
        let usable = || {
            let all = listed.iter().filter(fits);
            all.filter(|model| !any_native || is_native(model))
        };
        // The price says how capable a model is.
        let best = usable().max_by_key(price);
        let small = usable().filter(|model| price(model).is_some());
        let small = small.min_by_key(price).or(best);
        let lineup = match (best, small) {
            _ if has_own => None,
            (Some(best), Some(small)) => Some(Lineup {
                fable: best.id.clone(),
                opus: best.id.clone(),
                sonnet: best.id.clone(),
                haiku: small.id.clone(),
            }),
            // An older gateway doesn't say enough about its models to choose one.
            _ if chosen.is_some() => None,
            _ => bail!(
                "name a model with --model, because your key can't use a chat model there that {} can work with",
                tool.title()
            ),
        };
        let used = main_model(tool, chosen.as_ref(), lineup.as_ref());
        let used = listed
            .iter()
            .find(|model| model.id == used && !is_native(model));
        Ok(Self {
            unknown: unknown_settings(tool, has),
            chosen: chosen.is_some(),
            context_tokens: used.and_then(|model| model.context_tokens),
            max_output_tokens: used.and_then(|model| model.max_output_tokens),
            searches: false,
            lineup,
        })
    }

    /// Says which model was picked, unless the user did.
    fn explain(&self, tool: Tool) -> Option<String> {
        let lineup = self.lineup.as_ref().filter(|_| !self.chosen)?;
        let small = if tool == Tool::Claude && lineup.haiku != lineup.opus {
            format!(", and {} for small tasks", lineup.haiku)
        } else {
            String::new()
        };
        Some(format!(
            "{} uses {}{small}. Choose another with --model NAME",
            tool.title(),
            lineup.opus
        ))
    }
}

/// The gateway's name for the model that the tool will use most. Empty if it's the tool's own.
fn main_model<'a>(tool: Tool, named: Option<&'a String>, lineup: Option<&'a Lineup>) -> &'a str {
    match (named, lineup) {
        (Some(name), Some(lineup)) if tool == Tool::Claude => match name.as_str() {
            "fable" => &lineup.fable,
            "opus" | "best" => &lineup.opus,
            "sonnet" => &lineup.sonnet,
            "haiku" => &lineup.haiku,
            name => name,
        },
        (Some(name), _) => name,
        (None, Some(lineup)) => &lineup.opus,
        (None, None) => "",
    }
}

/// Claude Code's own settings that name a model which the gateway doesn't have.
fn unknown_settings(tool: Tool, has: impl Fn(&str) -> bool) -> Vec<&'static str> {
    if tool != Tool::Claude {
        return Vec::new();
    }
    let is_missing = |name: &&'static str| {
        let value = start::claude_setting(name).or_else(|| std::env::var(name).ok());
        value.is_some_and(|model| {
            // `opus[1m]` asks for a longer context, and `opus` for the newest one.
            let model = model.split('[').next().unwrap_or_default();
            let is_alias = [
                "best", "default", "fable", "haiku", "opus", "opusplan", "sonnet",
            ]
            .contains(&model);
            !model.is_empty() && !is_alias && !has(model)
        })
    };
    MODEL_SETTINGS.into_iter().filter(is_missing).collect()
}

/// The model that the user asked for in the tool's own arguments.
fn named_model(tool: Tool, args: &[String]) -> Option<String> {
    let mut named = None;
    let mut args = args.iter().take_while(|arg| *arg != "--");
    while let Some(arg) = args.next() {
        let in_config = |value: &str| {
            let model = value.strip_prefix("model=")?;
            Some(model.trim_matches('"').to_owned())
        };
        let found = match arg.as_str() {
            "--model" => args.next().cloned(),
            "-m" if tool == Tool::Codex => args.next().cloned(),
            "-c" | "--config" if tool == Tool::Codex => {
                args.next().and_then(|value| in_config(value))
            }
            arg => arg.strip_prefix("--model=").map(str::to_owned),
        };
        named = found.or(named);
    }
    named
}

fn command(
    tool: Tool,
    settings: Option<&Settings>,
    at: &str,
    key: &str,
    models: &Models,
    args: &[String],
) -> Command {
    let mut command = Command::new(spawn::program(tool.program()));
    match tool {
        Tool::Claude => {
            command.env_remove("ANTHROPIC_API_KEY");
            if let Some(Settings(path)) = settings {
                command.arg("--settings").arg(path);
            }
        }
        Tool::Codex => {
            let provider = format!(
                "model_providers.relayorb={{name=\"RelayOrb\",base_url=\"{at}/v1\",\
                 env_key=\"RELAYORB_KEY\",wire_api=\"responses\",\
                 supports_standalone_web_search={}}}",
                models.lineup.is_none()
            );
            command.env("RELAYORB_KEY", key).args([
                "-c",
                "model_provider=\"relayorb\"",
                "-c",
                &provider,
            ]);
            if let Some(lineup) = &models.lineup {
                // Only OpenAI's models can use its search. Others need the gateway's.
                let word = if models.searches { "live" } else { "disabled" };
                command.args(["-c", &format!("web_search=\"{word}\"")]);
                if !models.chosen {
                    command.args(["-c", &format!("model=\"{}\"", lineup.opus)]);
                }
            }
            if let Some(tokens) = models.context_tokens {
                command.args(["-c", &format!("model_context_window={tokens}")]);
            }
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
        let address = "http://127.0.0.1:9000";
        let args = ["-p".to_owned(), "hi".to_owned()];
        let set = claude_variables(address, "rk-1", &Models::default());
        assert_eq!(set["ANTHROPIC_BASE_URL"], "http://127.0.0.1:9000");
        assert_eq!(set["ANTHROPIC_AUTH_TOKEN"], "rk-1");
        assert_eq!(set["ANTHROPIC_API_KEY"], "");
        assert_eq!(set["CLAUDE_CODE_USE_FOUNDRY"], "");
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::write(dir.path(), &set).unwrap();
        let none = Models::default();
        let claude = command(Tool::Claude, Some(&settings), address, "rk-1", &none, &args);
        let text = format!("{claude:?}");
        assert!(text.contains("--settings") && !text.contains("rk-1"));
        let file = settings.0.clone();
        assert!(std::fs::read_to_string(&file).unwrap().contains("rk-1"));
        drop(settings);
        assert!(!file.exists());
        let codex = command(Tool::Codex, None, address, "rk-2", &none, &args);
        let text = format!("{:?}", codex.get_args().collect::<Vec<_>>());
        assert!(text.contains("http://127.0.0.1:9000/v1") && !text.contains("rk-2"));
    }

    #[test]
    fn a_gateway_elsewhere_says_which_models_it_has() {
        let list = |own: &str| -> Vec<Listed> {
            serde_json::from_value(serde_json::json!([
                {"id":"big","native_api":own,"context_tokens":128_000,"max_output_tokens":16_000,
                 "prices":{"output_micros_per_million":9}},
                {"id":"small","native_api":"chat","context_tokens":64_000,"max_output_tokens":8_000,
                 "prices":{"output_micros_per_million":1}},
                {"id":"mixed","native_api":"chat","context_tokens":64_000,"max_output_tokens":8_000,
                 "prices":null},
                {"id":"embed","native_api":"chat","prices":null}]))
            .unwrap()
        };
        let found = Models::elsewhere(Tool::Claude, list("chat"), false, &[]).unwrap();
        assert_eq!(found.context_tokens, Some(128_000));
        let lineup = found.lineup.unwrap();
        // Claude under a name of its own, as on Bedrock.
        let mut cloud = list("messages");
        cloud[0].id = "claude-prod".to_owned();
        let found = Models::elsewhere(Tool::Claude, cloud, false, &[]).unwrap();
        assert_eq!(found.lineup.unwrap().haiku, "claude-prod");
        // An older gateway.
        let old = serde_json::from_value(
            serde_json::json!([{"id":"claude-opus-4-8","owned_by":"anthropic"}]),
        );
        let old = Models::elsewhere(Tool::Claude, old.unwrap(), false, &[]);
        assert!(old.unwrap().lineup.is_none());
        assert_eq!((&*lineup.opus, &*lineup.haiku), ("big", "small"));
        let args = ["--model".to_owned(), "sonnet".to_owned()];
        let named = Models::elsewhere(Tool::Claude, list("chat"), false, &args).unwrap();
        assert_eq!(named.context_tokens, Some(128_000));
        let mut own = list("messages");
        own[0].id = "claude-opus-5".to_owned();
        let own = Models::elsewhere(Tool::Claude, own, false, &[]).unwrap();
        assert!(own.lineup.is_none() && own.context_tokens.is_none());
        assert!(Models::elsewhere(Tool::Codex, Vec::new(), false, &[]).is_err());
    }

    fn models(tool: Tool, providers: &[&str], args: &[&str]) -> Models {
        let list = List::shipped();
        let config = start::starting_config(&list, false, providers, &[]).unwrap();
        let (config, _) = live::expand(config, &list);
        let dir = tempfile::tempdir().unwrap();
        let ledger = Ledger::open(&super::super::ledger::test_path(dir.path())).unwrap();
        let priced = Priced::load(&config, &ledger).unwrap();
        let lineup = Lineup::choose(&priced, &list).unwrap();
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        Models::new(tool, &config, &priced, lineup, &args)
    }

    #[test]
    fn a_gateway_without_a_tools_own_models_picks_some() {
        let native = models(Tool::Claude, &["anthropic", "openai"], &[]);
        assert!(native.lineup.is_none() && native.context_tokens.is_none());
        let on_gpt = models(Tool::Claude, &["openai"], &[]);
        let lineup = on_gpt.lineup.clone().unwrap();
        let known = &List::shipped().providers["openai"].quickstart;
        assert!(lineup.opus == known[1] && lineup.haiku == known[3]);
        assert!(on_gpt.explain(Tool::Claude).unwrap().contains(&lineup.opus));
        let address = "http://127.0.0.1:9000";
        let set = claude_variables(address, "rk", &on_gpt);
        assert_eq!(set["ANTHROPIC_MODEL"], lineup.opus);
        assert_eq!(set["ANTHROPIC_DEFAULT_OPUS_MODEL"], lineup.opus);
        assert!(set.contains_key("CLAUDE_CODE_MAX_CONTEXT_TOKENS"));
        // The user's own choice wins.
        let own = models(
            Tool::Claude,
            &["openai"],
            &["-p", "hi", "--model", "gpt-4o"],
        );
        assert!(own.explain(Tool::Claude).is_none());
        assert_eq!(own.context_tokens, Some(128_000));
        assert_eq!(own.max_output_tokens, Some(16_384));
        assert!(!claude_variables(address, "rk", &own).contains_key("ANTHROPIC_MODEL"));
        let on_claude = models(Tool::Codex, &["anthropic", "groq"], &["exec", "hi"]);
        let text = format!(
            "{:?}",
            command(Tool::Codex, None, address, "rk", &on_claude, &[])
        );
        assert!(text.contains("model=\\\"claude-opus-"), "{text}");
        assert!(text.contains("model_context_window="), "{text}");
        let own = models(
            Tool::Codex,
            &["groq"],
            &["exec", "-m", "groq/openai/gpt-oss-120b"],
        );
        assert!(own.chosen && own.context_tokens == Some(131_072));
        for provider in ["groq", "gemini", "deepseek", "xai", "openrouter", "cohere"] {
            let lineup = models(Tool::Claude, &[provider], &[]).lineup.unwrap();
            assert!(lineup.opus.starts_with(provider) && lineup.haiku.starts_with(provider));
        }
    }
}
