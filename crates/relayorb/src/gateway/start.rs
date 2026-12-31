//! `relayorb start`: finds the provider keys on this machine, writes a config for them, makes a
//! first key and serves. After that, the same command only serves.

use std::{
    collections::BTreeMap,
    env, fs,
    io::{IsTerminal, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};

use super::{
    admin,
    config::{self, App, Config},
    keys,
    ledger::{Ledger, Scope},
    manage::TERMINAL,
    prices::{self, List},
    providers::{self, NAMED},
    short_usd,
};

pub const ADMIN_KEY: &str = "RELAYORB_ADMIN_KEY";
pub const FIRST_KEY: &str = "RELAYORB_KEY";

/// The longest reply to allow. Models allow more, and every request without a limit of its own
/// would hold funds for all of it.
const LONGEST_REPLY: u32 = 32_000;
/// Agents ask for what they need, and Claude Code asks for this much.
const LONGEST_CLAUDE_REPLY: u32 = 64_000;

/// What a provider's models are called here. OpenAI's and Anthropic's keep the names that their
/// own tools use.
fn patterns(provider: &str) -> Vec<(String, String)> {
    let same = |names: &[&str]| {
        names
            .iter()
            .map(|name| ((*name).to_owned(), (*name).to_owned()))
            .collect()
    };
    match provider {
        "openai" => same(&[
            "gpt-*",
            "chat-latest",
            "text-embedding-*",
            "tts-*",
            "whisper-*",
        ]),
        "anthropic" => same(&["claude-*"]),
        named => vec![(format!("{named}/*"), "*".to_owned())],
    }
}

/// Where a key was found.
struct Found {
    provider: &'static str,
    title: &'static str,
    variable: &'static str,
    key: String,
    /// The file it's in, unless it's in the environment.
    file: Option<PathBuf>,
}

/// The providers that need nothing but a key: name, title and the variable for the key.
pub fn hosted() -> impl Iterator<Item = (&'static str, &'static str, &'static str)> {
    providers::all().filter_map(|provider| {
        let variable = provider.usual_key()?;
        // The others need more than a key.
        let simple = match provider {
            config::Provider::Openai | config::Provider::Anthropic => true,
            config::Provider::Named(named) => {
                !named.base_url.is_empty()
                    && named.platform != Some(super::platforms::Platform::Watsonx)
                    // Their prices aren't public.
                    && !["nebius", "nvidia_nim"].contains(&named.name)
            }
            _ => false,
        };
        simple.then(|| (provider.name(), provider.title(), variable))
    })
}

fn home() -> PathBuf {
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    home.map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn claude_folder() -> PathBuf {
    env::var_os("CLAUDE_CONFIG_DIR").map_or_else(|| home().join(".claude"), PathBuf::from)
}

/// Files that often hold provider keys, with the variables in each.
fn key_files() -> Vec<(PathBuf, BTreeMap<String, String>)> {
    let mut files = Vec::new();
    for name in [".env", ".env.local"] {
        let path = env::current_dir().unwrap_or_default().join(name);
        if let Some(found) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| config::parse_variables(&text).ok())
        {
            files.push((path, found));
        }
    }
    let read = |path: &Path| -> Option<Value> {
        serde_json::from_str(&fs::read_to_string(path).ok()?).ok()
    };
    let strings = |value: &Value| {
        let fields = value.as_object().into_iter().flatten();
        fields
            .filter_map(|(name, value)| Some((name.clone(), value.as_str()?.to_owned())))
            .collect()
    };
    let claude = claude_folder().join("settings.json");
    if let Some(settings) = read(&claude) {
        files.push((claude, strings(&settings["env"])));
    }
    let codex = env::var_os("CODEX_HOME").map_or_else(|| home().join(".codex"), PathBuf::from);
    let codex = codex.join("auth.json");
    if let Some(auth) = read(&codex) {
        files.push((codex, strings(&auth)));
    }
    files
}

/// What the user's Claude Code settings give a variable, in this project or for all of them.
pub fn claude_setting(name: &str) -> Option<String> {
    let project = env::current_dir().unwrap_or_default().join(".claude");
    let files = [
        project.join("settings.local.json"),
        project.join("settings.json"),
        claude_folder().join("settings.json"),
    ];
    files.iter().find_map(|path| {
        let settings: Value = serde_json::from_str(&fs::read_to_string(path).ok()?).ok()?;
        Some(settings["env"][name].as_str()?.to_owned())
    })
}

/// Where a source sends this provider's requests, if it says so.
fn base_url(provider: &str, value: impl Fn(&str) -> Option<String>) -> Option<String> {
    let names: &[&str] = match provider {
        "openai" => &["OPENAI_BASE_URL", "OPENAI_API_BASE"],
        "anthropic" => &["ANTHROPIC_BASE_URL"],
        _ => &[],
    };
    let mut urls = names.iter().filter_map(|name| value(name));
    urls.find(|url| !url.is_empty())
}

/// The other server that a key is for, if it isn't for the provider itself. What the key's own
/// source says decides. If it says nothing, one address elsewhere in the others is enough.
fn elsewhere(provider: &str, own: Option<String>, others: Vec<String>) -> Option<String> {
    let urls = own.map_or(others, |own| vec![own]);
    urls.into_iter().find_map(|url| {
        // What isn't a whole address, such as `localhost:4000`, isn't the provider's either.
        let host = reqwest::Url::parse(&url)
            .ok()
            .and_then(|url| Some(url.host_str()?.to_owned()))
            .unwrap_or(url);
        (providers::hosted_at(&host) != Some(provider)).then_some(host)
    })
}

fn find_keys() -> Vec<Found> {
    let files = key_files();
    let mut all = Vec::new();
    for (provider, title, variable) in hosted() {
        let usable = |key: &String| !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic());
        let ours = |host: Option<String>, place: &str| {
            if let Some(host) = &host {
                eprintln!("  {title}: skipped {variable} {place}, because it goes with {host}");
            }
            host.is_none()
        };
        // Programs read these files on top of each other and of the environment.
        let is_env = |path: &Path| {
            let name = path.file_name().unwrap_or_default();
            name.to_string_lossy().starts_with(".env")
        };
        let in_environment = base_url(provider, config::variable);
        let near: Vec<String> = files
            .iter()
            .filter(|(path, _)| is_env(path))
            .filter_map(|(_, variables)| base_url(provider, |name| variables.get(name).cloned()))
            .collect();
        let set = config::variable(variable)
            .filter(usable)
            .filter(|_| {
                let host = elsewhere(provider, in_environment.clone(), near.clone());
                ours(host, "in the environment")
            })
            .map(|key| (key, None));
        let found = set.or_else(|| {
            files.iter().find_map(|(path, variables)| {
                let key = variables.get(variable).filter(|key| usable(key))?;
                let own = base_url(provider, |name| variables.get(name).cloned());
                let mut others: Vec<String> = in_environment.clone().into_iter().collect();
                if is_env(path) {
                    others.extend(near.clone());
                }
                let host = elsewhere(provider, own, others);
                if !ours(host, &format!("in {}", path.display())) {
                    return None;
                }
                Some((key.clone(), Some(path.clone())))
            })
        });
        // A key that this gateway made isn't a provider's.
        if let Some((key, file)) = found.filter(|(key, _)| !key.starts_with("rk-")) {
            all.push(Found {
                provider,
                title,
                variable,
                key,
                file,
            });
        }
    }
    all
}

/// Asks for a key, and tells whose it is by how it starts.
fn ask_for_key() -> Result<Option<Found>> {
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(None);
    }
    eprintln!("No provider key found in the environment, .env, Claude Code or Codex.");
    let key = rpassword::prompt_password(
        "Paste an API key from Anthropic, OpenAI, Google, Groq, xAI or OpenRouter (hidden), or press \
         Enter to add one in the dashboard: ",
    )?;
    let key = key.trim().to_owned();
    if key.is_empty() {
        return Ok(None);
    }
    let whose = [
        ("sk-ant-", "anthropic"),
        ("sk-or-", "openrouter"),
        ("sk-", "openai"),
        ("gsk_", "groq"),
        ("AIza", "gemini"),
        ("xai-", "xai"),
    ];
    let provider = whose
        .iter()
        .find(|(start, _)| key.starts_with(start))
        .map(|(_, provider)| *provider)
        .context(
            "that key doesn't look like one of theirs. Set your provider's variable instead; \
             `relayorb gateway providers` lists them",
        )?;
    let (provider, title, variable) = hosted()
        .find(|(name, ..)| *name == provider)
        .context("no such provider")?;
    Ok(Some(Found {
        provider,
        title,
        variable,
        key,
        file: Some(PathBuf::new()),
    }))
}

/// Whether the provider takes the key, from a call that costs nothing. `None` means that it
/// can't be told, for instance offline.
pub async fn works(provider: &str, key: &str) -> Option<bool> {
    let client = checking_client().ok()?;
    let request = match provider {
        "anthropic" => client
            .get("https://api.anthropic.com/v1/models")
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01"),
        "openai" => client
            .get("https://api.openai.com/v1/models")
            .bearer_auth(key),
        // Anyone may list its models.
        "openrouter" => client
            .get("https://openrouter.ai/api/v1/key")
            .bearer_auth(key),
        name => {
            let named = NAMED.iter().find(|named| named.name == name)?;
            let Some(format) = named.format else {
                let url = format!("{}/models", named.base_url);
                return answered(client.get(url).bearer_auth(key)).await;
            };
            let (header, key) = format.key_header(&key.parse().ok()?).ok()?;
            client
                .get(format!("{}{}", named.base_url, format.key_check()?))
                .header(header, key)
        }
    };
    answered(request).await
}

fn checking_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(super::USER_AGENT)
        .timeout(Duration::from_secs(4))
        .build()
}

async fn answered(request: reqwest::RequestBuilder) -> Option<bool> {
    let response = request.send().await.ok()?;
    match response.status().as_u16() {
        // With 403 the key may only lack the right to list models. ElevenLabs says that in words.
        401 => {
            let why = response.text().await.unwrap_or_default();
            (!why.contains("missing_permissions")).then_some(false)
        }
        // Gemini and xAI.
        400 => is_about_the_key(&response.text().await.unwrap_or_default()).then_some(false),
        200 => Some(true),
        _ => None,
    }
}

/// Whether a provider says with status 400 that the key is wrong.
pub fn is_about_the_key(message: &str) -> bool {
    message.contains("valid API key") || message.contains("Incorrect API key")
}

/// The other server that the key where the gateway runs is for, if it says so.
pub fn goes_with(provider: &str) -> Option<String> {
    elsewhere(provider, base_url(provider, config::variable), Vec::new())
}

/// The models of servers on this machine, by provider name.
async fn local_models(client: &reqwest::Client) -> Vec<(&'static str, &'static str, Vec<String>)> {
    let mut all = Vec::new();
    // The other two use ports that many programs use.
    for named in NAMED
        .iter()
        .filter(|named| matches!(named.name, "ollama" | "lm_studio"))
    {
        let url = format!(
            "{}/models",
            named.base_url.replace("localhost", "127.0.0.1")
        );
        let Ok(response) = client.get(url).send().await else {
            continue;
        };
        let Ok(list) = response.json::<Value>().await else {
            continue;
        };
        let models: Vec<String> = list["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| Some(model["id"].as_str()?.to_owned()))
            .collect();
        if !models.is_empty() {
            all.push((named.name, named.title, models));
        }
    }
    all
}

/// A config for these providers.
pub fn starting_config(
    list: &List,
    price_updates: bool,
    found: &[&str],
    local: &[(&str, Vec<String>)],
) -> Result<Config> {
    let mut routes = BTreeMap::new();
    for provider in found {
        for (name, model) in patterns(provider) {
            let known = list
                .models(provider)
                .any(|listed| listed == model || config::matched(&model, listed).is_some());
            if !known {
                continue;
            }
            let most = if *provider == "anthropic" {
                LONGEST_CLAUDE_REPLY
            } else {
                LONGEST_REPLY
            };
            let mut route = json!({"provider":provider,"model":model});
            if !model.starts_with("text-embedding") {
                route["max_output_tokens"] = json!(most);
            }
            routes.insert(name, route);
        }
    }
    for (provider, models) in local {
        for model in models {
            routes.insert(
                format!("{provider}/{model}"),
                json!({"provider":provider,"model":model}),
            );
        }
    }
    let config: Config = serde_json::from_value(
        json!({"admin_key_env":ADMIN_KEY,"price_updates":price_updates,"routes":routes}),
    )?;
    config.validate()?;
    Ok(config)
}

/// Adds variables to the private file next to the config.
pub fn remember(config: &Path, variables: &[(&str, &str)]) -> Result<()> {
    if variables.is_empty() {
        return Ok(());
    }
    let path = config.with_extension("env");
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let earlier = fs::read(&path).unwrap_or_default();
    let mut file = options
        .open(&path)
        .with_context(|| format!("write {}", path.display()))?;
    // The mode above only counts for a new file.
    #[cfg(unix)]
    file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    let mut lines = String::new();
    if earlier.last().is_some_and(|last| *last != b'\n') {
        lines.push('\n');
    }
    for (name, value) in variables {
        lines += &format!("{name}={value}\n");
    }
    file.write_all(lines.as_bytes())?;
    Ok(())
}

pub fn usual_config() -> PathBuf {
    home().join(".relayorb").join("relayorb.json")
}

/// The config to use. One that lies in this folder is only used when it's named, because it
/// decides which servers get the keys, and the folder may be somebody else's project.
pub fn config_path(named: Option<PathBuf>) -> PathBuf {
    named.unwrap_or_else(|| {
        if Path::new("relayorb.json").exists() {
            eprintln!("To use the relayorb.json in this folder, add --config relayorb.json");
        }
        usual_config()
    })
}

/// What this machine has to start with.
struct Usable {
    /// Keys from files, by variable, to be kept next to the config.
    copied: Vec<(&'static str, String)>,
    providers: Vec<&'static str>,
    local: Vec<(&'static str, &'static str, Vec<String>)>,
}

async fn usable_keys(check_keys: bool, may_ask: bool) -> Result<Usable> {
    let client = checking_client()?;
    let mut found = find_keys();
    let local = local_models(&client).await;
    if may_ask && found.is_empty() && local.is_empty() {
        found.extend(ask_for_key()?);
    }
    let checks = found.iter().map(|one| async {
        if check_keys {
            works(one.provider, &one.key).await
        } else {
            None
        }
    });
    let checks = futures_util::future::join_all(checks).await;
    let mut copied = Vec::new();
    let mut usable = Vec::new();
    for (one, check) in found.iter().zip(checks) {
        let place = match &one.file {
            Some(file) if file.as_os_str().is_empty() => String::new(),
            Some(file) => format!(" in {}", file.display()),
            None => " in the environment".to_owned(),
        };
        if check == Some(false) {
            eprintln!(
                "  {}: {}{place} was refused, so it's left out. Replace it and run this again",
                one.title, one.variable
            );
            continue;
        }
        eprintln!("  {}: {}{place}", one.title, one.variable);
        if one.file.is_some() {
            copied.push((one.variable, one.key.clone()));
        }
        usable.push(one.provider);
    }
    for (_, title, models) in &local {
        eprintln!("  {title}: {} running on this machine", models.len());
    }
    if usable.is_empty() && local.is_empty() {
        eprintln!("  None that works yet. You can add one in the dashboard");
    }
    Ok(Usable {
        copied,
        providers: usable,
        local,
    })
}

/// Looks again for keys when a gateway was set up without any and has nothing else either. One set
/// since then adds its provider's models to the config.
pub async fn fill(path: &Path, db: &Path, check_keys: bool) -> Result<()> {
    let config = Config::read(path)?;
    let ledger = Ledger::open(db)?;
    if !is_untouched(&config, &ledger.read(super::live::Managed::read)?) {
        return Ok(());
    }
    let found = usable_keys(check_keys, false).await?;
    if found.providers.is_empty() && found.local.is_empty() {
        return Ok(());
    }
    let list = List::current(&ledger, Some(&config))?;
    if let Err(err) = add_models(path, &config, &list, found) {
        eprintln!(
            "  Could not add their models to {}: {err:#}. Connect the provider in the dashboard",
            path.display()
        );
    }
    Ok(())
}

/// Whether a config is still what `set_up` writes when it finds no keys.
fn is_untouched(config: &Config, managed: &super::live::Managed) -> bool {
    config.admin_key_env.as_deref() == Some(ADMIN_KEY)
        && config.routes.is_empty()
        && config.pools.is_empty()
        && config.apps.is_empty()
        && config.mcp_servers.is_empty()
        && config.agents.is_empty()
        && config.pass_through.is_empty()
        && managed.rows.is_empty()
}

fn add_models(path: &Path, config: &Config, list: &List, found: Usable) -> Result<()> {
    let local = found.local.into_iter();
    let local: Vec<_> = local.map(|(name, _, models)| (name, models)).collect();
    let new = starting_config(list, config.price_updates, &found.providers, &local)?;
    // It may be a link to a file elsewhere. The rest of it stays as it is written.
    let real = fs::canonicalize(path)?;
    let mut file: Value = serde_json::from_str(&fs::read_to_string(&real)?)?;
    file["routes"] = json!(new.routes);
    let next = real.with_extension("json.new");
    fs::write(&next, serde_json::to_string_pretty(&file)? + "\n")?;
    let copied = found.copied.iter();
    let copied: Vec<_> = copied.map(|(name, key)| (*name, key.as_str())).collect();
    let kept = remember(path, &copied).and_then(|()| Ok(fs::rename(&next, &real)?));
    if kept.is_err() {
        let _ = fs::remove_file(&next);
    }
    kept?;
    config::load_variables(path)
}

/// Writes a config for the keys that this machine has. Without any, the gateway starts empty, and
/// they are added in the dashboard.
pub async fn set_up(
    path: &Path,
    db: &Path,
    price_updates: bool,
    check_keys: bool,
    daily: Option<i64>,
) -> Result<()> {
    ensure!(daily != Some(0), "--daily-usd must be more than 0");
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    // What an earlier try left.
    config::load_variables(path)?;
    let Usable {
        copied,
        providers: usable,
        local,
    } = usable_keys(check_keys, true).await?;
    let mut variables: Vec<(&str, &str)> = Vec::new();
    variables.extend(copied.iter().map(|(name, key)| (*name, key.as_str())));
    let ledger = Ledger::open(db)?;
    let models: Vec<_> = local
        .into_iter()
        .map(|(name, _, models)| (name, models))
        .collect();
    let list = List::current(&ledger, None)?;
    let config = starting_config(&list, price_updates, &usable, &models)?;
    let admin = keys::generate();
    if config::variable(ADMIN_KEY).is_none() {
        variables.push((ADMIN_KEY, &admin));
    }
    let first = match daily {
        Some(daily) if ledger.keys()?.is_empty() => {
            let config = super::live::config(&config, &ledger)?;
            Some(new_key(&config, &ledger, "default", daily)?)
        }
        _ => None,
    };
    if let Some(key) = &first {
        variables.push((FIRST_KEY, key));
    }
    remember(path, &variables)?;
    // The last thing, so that a setup that stopped half way starts over.
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all((serde_json::to_string_pretty(&config)? + "\n").as_bytes())?;
    eprintln!(
        "\nWrote {} and, with the secrets, {}",
        path.display(),
        path.with_extension("env").display()
    );
    if price_updates && prices::due(&config, &ledger)? {
        let refresh = prices::refresh_unattended(&config, &ledger);
        let _ = tokio::time::timeout(Duration::from_secs(5), refresh).await;
    }
    Ok(())
}

/// Makes the admin key that a config written by hand names and nobody has set yet.
pub fn make_admin_key(path: &Path) -> Result<bool> {
    config::load_variables(path)?;
    let named = Config::read(path)?.admin_key_env;
    if named.as_deref() != Some(ADMIN_KEY) || config::variable(ADMIN_KEY).is_some() {
        return Ok(false);
    }
    remember(path, &[(ADMIN_KEY, &keys::generate())])?;
    Ok(true)
}

/// Makes a key for every model, with a daily budget.
pub fn new_key(config: &Config, ledger: &Ledger, name: &str, daily: i64) -> Result<String> {
    let app = App {
        allowed_routes: vec!["*".to_owned()],
        requests_per_minute: Some(300),
        daily_budget_micros: Some(daily),
        ..App::default()
    };
    admin::create_key(config, ledger, &TERMINAL, name, &app, None, None)
}

/// How this program was started, for the commands that it suggests.
pub fn command() -> &'static str {
    if env::var("npm_command").is_ok_and(|command| command == "exec") {
        "npx @khalidsaidi/relayorb"
    } else {
        "relayorb"
    }
}

/// The address to reach a gateway that listens here.
pub fn reachable(address: SocketAddr) -> SocketAddr {
    if address.ip().is_unspecified() {
        SocketAddr::from(([127, 0, 0, 1], address.port()))
    } else {
        address
    }
}

/// A secret to show, or where it is. Logs of services and containers are read by others, so only
/// a terminal shows one again after it was made.
fn shown(variable: &str, key: String, new: bool) -> String {
    if env::var(variable).is_ok() {
        format!("the one in {variable}")
    } else if !for_an_agent() && (new || std::io::stderr().is_terminal()) {
        key
    } else {
        format!("{variable} in the .env file next to the config")
    }
}

/// Whether a coding agent runs this. What it reads goes to a model, so it gets no secrets.
pub fn for_an_agent() -> bool {
    const SET_BY_AGENTS: [&str; 6] = [
        "AI_AGENT",
        "CLAUDECODE",
        "CODEX_SANDBOX",
        "CODEX_THREAD_ID",
        "CURSOR_AGENT",
        "GEMINI_CLI",
    ];
    SET_BY_AGENTS.iter().any(|name| env::var_os(name).is_some())
}

/// Shows the dashboard in the user's browser, if there is one to show it in. True once the page has
/// used the link.
async fn open_in_browser(url: &str, is_used: impl Fn() -> bool) -> bool {
    let has_screen = ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| env::var_os(name).is_some());
    // Kept until the browser has read it.
    let mut page = None;
    let mut opener = if cfg!(windows) || env::var_os("WSL_DISTRO_NAME").is_some() {
        // Not `cmd /c start`, which reads signs in the address.
        let mut opener = std::process::Command::new("rundll32.exe");
        opener.args(["url.dll,FileProtocolHandler", url]);
        opener
    } else if cfg!(target_os = "macos") || has_screen {
        // Everyone on this machine can see arguments, so the link goes into a file.
        let Ok(file) = Page::write(url) else {
            return false;
        };
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        let mut opener = std::process::Command::new(program);
        opener.arg(&file.0);
        page = Some(file);
        opener
    } else {
        return false;
    };
    opener
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let Ok(mut opener) = opener.spawn() else {
        return false;
    };
    let mut used = false;
    // Some openers stay for as long as the browser is open.
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        used = is_used();
        let failed = matches!(opener.try_wait(), Ok(Some(status)) if !status.success());
        if used || failed {
            break;
        }
    }
    drop(page);
    used
}

/// A page that only this user can read, and that leads to another. It's gone when this is.
struct Page(PathBuf);

impl Page {
    fn write(url: &str) -> Result<Self> {
        // Browsers in a sandbox can't read hidden folders, nor /tmp.
        let name = format!("relayorb-dashboard-{}.html", std::process::id());
        let path = home().join(name);
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&path)?;
        let page = Self(path);
        write!(
            file,
            "<!doctype html><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\">\
             <meta http-equiv=\"refresh\" content=\"0;url={url}\"><title>RelayOrb</title>"
        )?;
        Ok(page)
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Opens the dashboard, signed in as an admin. Without a browser on this machine, prints a link
/// that does it.
pub async fn show_dashboard(
    ledger: &Ledger,
    db: &Path,
    address: SocketAddr,
    open: bool,
) -> Result<()> {
    if let Some(version) = older_version(db) {
        bail!(
            "the gateway that is running is {version}. Update it first:\n\n  {0} stop\n  {0} start \
             --background",
            command()
        );
    }
    let secret = ledger.admin_link()?;
    let link = format!("http://{}{}", reachable(address), admin::link_path(&secret));
    let is_used = || matches!(ledger.is_admin_link(&secret), Ok(false));
    if open && open_in_browser(&link, is_used).await {
        eprintln!("The dashboard is open in your browser.");
        return Ok(());
    }
    eprintln!("Open the dashboard with this link:");
    println!("{link}");
    eprintln!("It works once, within 15 minutes.");
    Ok(())
}

/// `relayorb dashboard`: starts the gateway if it isn't running, and opens its dashboard.
pub async fn dashboard(path: &Path, db: &Path, open: bool) -> Result<()> {
    ensure!(
        path.exists(),
        "RelayOrb isn't set up yet. Start it with: {} start --background",
        command()
    );
    let config = Config::read_with(path, None, true)?;
    let address = running_at(db).unwrap_or(config.listen);
    let address = serve_if_needed(path, db, address).await?;
    show_dashboard(&Ledger::open(db)?, db, address, open).await
}

/// Starts the gateway in the background unless it runs already.
pub async fn serve_if_needed(path: &Path, db: &Path, address: SocketAddr) -> Result<SocketAddr> {
    match ask(address).await {
        Answer::Gateway => {}
        Answer::Another => return Err(port_taken(address)),
        Answer::Nothing => {
            in_background(path, db, address, &[]).await?;
            eprintln!(
                "Started RelayOrb in the background. Stop it with: {} stop",
                command()
            );
        }
    }
    Ok(address)
}

fn installed(tool: &str) -> bool {
    let folders = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&folders).any(|folder| folder.join(tool).is_file())
}

/// Says how to use a gateway that is running. `new` means that its keys were just made.
pub fn explain(config: &Config, address: SocketAddr, first: Option<String>, new: bool) {
    let at = reachable(address);
    let run = command();
    eprintln!("\nRelayOrb is ready\n");
    if let Some(key) = config.admin_key_env.as_deref().and_then(config::variable) {
        let name = config.admin_key_env.as_deref().unwrap_or_default();
        let key = shown(name, key, new);
        eprintln!("  Dashboard        http://{at}/admin\n  Admin key        {key}");
    }
    let new = new || first.is_some();
    let key = first
        .or_else(|| config::variable(FIRST_KEY))
        .map(|key| shown(FIRST_KEY, key, new));
    let Some(key) = key else {
        eprintln!("\n  Make a key with  {run} gateway key create NAME --daily-usd 5\n");
        return;
    };
    let line = &key;
    // This program can't start tools that are outside its container.
    let outside = Path::new("/.dockerenv").exists() && !(installed("claude") || installed("codex"));
    let (claude, codex) = if outside {
        (
            format!("ANTHROPIC_BASE_URL=http://{at} ANTHROPIC_AUTH_TOKEN=YOUR_KEY claude"),
            "https://relayorb.com/docs#codex".to_owned(),
        )
    } else {
        (format!("{run} claude"), format!("{run} codex"))
    };
    eprintln!(
        "  Your key         {line}\n\n  \
         Claude Code      {claude}\n  \
         Codex            {codex}\n  \
         OpenAI SDKs      base URL http://{at}/v1 with your key\n  \
         Anthropic SDKs   base URL http://{at} with your key\n"
    );
}

/// Says how to go on when the gateway has no models yet.
pub fn explain_empty(path: &Path, config: &Config, ledger: &Ledger) {
    let is_empty = super::live::config(config, ledger).is_ok_and(|all| {
        all.routes.is_empty() && all.mcp_servers.is_empty() && all.agents.is_empty()
    });
    // It looks for this one by itself.
    let named = env::var_os("RELAYORB_CONFIG").is_some_and(|named| Path::new(&named) == path);
    let which = match named || path == usual_config() {
        true => String::new(),
        false => format!(" --config {}", path.display()),
    };
    if is_empty && config.admin_key_env.is_some() {
        eprintln!(
            "It has no models yet. Connect a provider in the dashboard, which this opens:\n\n  \
             {} dashboard{which}\n",
            command()
        );
    }
}

/// What answers at an address.
pub enum Answer {
    Gateway,
    Another,
    Nothing,
}

pub async fn ask(address: SocketAddr) -> Answer {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .no_proxy()
        .build()
        .unwrap_or_default();
    let url = format!("http://{}/health", reachable(address));
    match client.get(url).send().await {
        Ok(response) if response.headers().contains_key("x-relayorb") => Answer::Gateway,
        Err(err) if err.is_connect() => Answer::Nothing,
        _ => Answer::Another,
    }
}

pub fn port_taken(address: SocketAddr) -> anyhow::Error {
    let next = SocketAddr::new(address.ip(), address.port().wrapping_add(1).max(1_024));
    anyhow::anyhow!(
        "another program uses {address}. Choose another address:\n\n  {} start --listen {next}",
        command()
    )
}

/// Serves in the background, and returns once it answers.
pub async fn in_background(
    path: &Path,
    db: &Path,
    address: SocketAddr,
    flags: &[&str],
) -> Result<()> {
    let log = path.with_extension("log");
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(&log)
        .with_context(|| format!("write {}", log.display()))?;
    let mut serve = std::process::Command::new(env::current_exe()?);
    serve
        // Everyone on this machine can see arguments, and the address of a database has a password.
        .env("RELAYORB_DB", db)
        .args(["gateway", "serve", "--config"])
        .arg(path)
        .args(["--listen", &address.to_string()])
        .args(flags)
        .stdin(Stdio::null())
        .stdout(file.try_clone()?)
        .stderr(file);
    // It outlives this terminal, and Ctrl-C here isn't for it.
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut serve, 0);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut serve, 0x0000_0208);
    let mut child = serve.spawn().context("start the gateway")?;
    for _ in 0..150 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if matches!(ask(address).await, Answer::Gateway) {
            return Ok(());
        }
        if child.try_wait()?.is_some() {
            break;
        }
    }
    let text = fs::read_to_string(&log).unwrap_or_default();
    let last = text.lines().last().unwrap_or("it said nothing");
    bail!(
        "the gateway didn't start: {last}\nIts log is {}",
        log.display()
    )
}

fn pid_file(db: &Path) -> PathBuf {
    db.with_extension("gateway.pid")
}

/// Notes which process serves this ledger, so that `relayorb stop` finds it.
pub struct Running(PathBuf);

impl Running {
    pub fn note(db: &Path, address: SocketAddr) -> Self {
        let path = pid_file(db);
        let _ = fs::write(
            &path,
            format!(
                "{}\n{address}\n{}\n",
                std::process::id(),
                env!("CARGO_PKG_VERSION")
            ),
        );
        Self(path)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn is_free(db: &Path) -> bool {
    fs::File::open(db.with_extension("gateway.lock")).is_ok_and(|lock| lock.try_lock().is_ok())
        || !db.with_extension("gateway.lock").exists()
}

/// The address of the gateway that serves this ledger, if one does.
pub fn running_at(db: &Path) -> Option<SocketAddr> {
    let noted = fs::read_to_string(pid_file(db)).ok()?;
    let address = noted.lines().nth(1)?.parse().ok()?;
    (!is_free(db)).then_some(address)
}

/// The version of the gateway that serves this ledger, if it's too old for links from here.
/// Before 1.7.0 they didn't note it.
fn older_version(db: &Path) -> Option<String> {
    running_at(db)?;
    let noted = fs::read_to_string(pid_file(db)).ok()?;
    match noted.lines().nth(2) {
        Some(_) => None,
        None => Some("older than 1.7.0".to_owned()),
    }
}

pub async fn stop(db: &Path) -> Result<()> {
    ensure!(
        !db.to_string_lossy().starts_with("postgres"),
        "gateways on PostgreSQL can run anywhere. Stop each one where it was started"
    );
    if is_free(db) {
        eprintln!("No gateway is running.");
        return Ok(());
    }
    let pid = fs::read_to_string(pid_file(db)).context(
        "the gateway that is running was started by an older version. Stop it where it was started",
    )?;
    let pid = pid.lines().next().unwrap_or_default();
    let pid: u32 = pid
        .trim()
        .parse()
        .context("read the gateway's process ID")?;
    #[cfg(unix)]
    let status = std::process::Command::new("kill")
        .arg(pid.to_string())
        .status();
    #[cfg(windows)]
    let status = std::process::Command::new("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdout(Stdio::null())
        .status();
    ensure!(
        status.is_ok_and(|status| status.success()),
        "could not stop process {pid}"
    );
    // Requests that are running may finish first.
    for _ in 0..300 {
        if is_free(db) {
            eprintln!("Stopped.");
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    bail!("the gateway is still finishing requests. It stops when they are done")
}

/// How much of a key's daily budget is left, for the line after a session.
pub fn left_today(ledger: &Ledger, name: &str) -> Result<String> {
    let totals = ledger.all_totals(vec![Scope::Key(name.to_owned())])?;
    let totals = totals.first().context("no such key")?;
    let key = ledger.keys()?.into_iter().find(|key| key.name == name);
    let budget = key.and_then(|key| key.settings.daily_budget_micros);
    let spent = totals.spent_today_micros;
    Ok(match budget {
        Some(budget) => format!(
            "{} spent today through RelayOrb, {} of {} left",
            short_usd(round(spent)),
            short_usd(round_down((budget - spent - totals.held_micros).max(0))),
            short_usd(budget)
        ),
        None => format!("{} spent today through RelayOrb", short_usd(round(spent))),
    })
}

/// To the cent, or to a hundredth of one for small amounts.
fn round(micros: i64) -> i64 {
    let step = if micros < 1_000_000 { 100 } else { 10_000 };
    (micros + step / 2) / step * step
}

/// The same, but never more than there is.
fn round_down(micros: i64) -> i64 {
    let step = if micros < 1_000_000 { 100 } else { 10_000 };
    micros / step * step
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_join_the_private_file_without_harm() {
        let dir = tempfile::tempdir().unwrap();
        let (config, file) = (
            dir.path().join("relayorb.json"),
            dir.path().join("relayorb.env"),
        );
        fs::write(&file, "OPENAI_API_KEY=sk-abc").unwrap();
        remember(&config, &[("A", "1"), ("B", "2")]).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "OPENAI_API_KEY=sk-abc\nA=1\nB=2\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_key_for_another_server_stays_there() {
        let at = |url: &str| elsewhere("openai", Some(url.to_owned()), Vec::new());
        assert_eq!(
            at("https://llm.corp.example/v1").as_deref(),
            Some("llm.corp.example")
        );
        assert_eq!(at("https://eu.api.openai.com/v1"), None);
        let blank = config::parse_variables("OPENAI_BASE_URL= # optional\nA=b#c # d\nE=\"f # g\"");
        let blank = blank.unwrap();
        assert_eq!(
            (blank["OPENAI_BASE_URL"].as_str(), blank["A"].as_str()),
            ("", "b#c")
        );
        assert_eq!(blank["E"], "f # g");
        // Without a scheme it isn't a whole address, but it still isn't OpenAI's.
        assert!(at("localhost:4000").is_some() && at("proxy").is_some());
        // What goes with the key decides, and otherwise any other server that is named.
        let (own, proxy) = ("https://api.openai.com/v1", "https://llm.corp.example/v1");
        let others = |urls: &[&str]| urls.iter().map(|url| (*url).to_owned()).collect();
        let own_key = |own: Option<&str>, all| elsewhere("openai", own.map(str::to_owned), all);
        assert_eq!(own_key(Some(own), others(&[proxy])), None);
        assert!(own_key(Some(proxy), others(&[own])).is_some());
        assert!(own_key(None, others(&[own, proxy])).is_some());
        assert_eq!(own_key(None, Vec::new()), None);
        // A blank value says nothing.
        let named = |blank: &str| {
            let value = blank.to_owned();
            base_url("openai", move |name| {
                (name == "OPENAI_BASE_URL").then(|| value.clone())
            })
        };
        assert_eq!(named(""), None);
        assert_eq!(base_url("groq", |_| Some(proxy.into())), None);
    }

    #[test]
    fn starting_configs_cover_the_providers_found() {
        let list = List::shipped();
        let all: Vec<&str> = hosted().map(|(name, ..)| name).collect();
        assert!(all.len() >= 24, "{all:?}");
        let config = starting_config(
            &list,
            true,
            &all,
            &[("ollama", vec!["llama3.3:70b".to_owned()])],
        )
        .unwrap();
        assert!(config.listen.ip().is_loopback());
        let (expanded, _) = super::super::live::expand(config.clone(), &list);
        expanded.validate().unwrap();
        for name in [
            "claude-opus-5-6",
            "gpt-4o-mini",
            "text-embedding-3-small",
            "groq/openai/gpt-oss-120b",
            "ollama/llama3.3:70b",
        ] {
            let route = expanded
                .routes
                .get(name)
                .unwrap_or_else(|| panic!("{name}"));
            list.resolve(route, prices::today()).unwrap();
        }
        // A cap for a whole family never raises one model's own limit.
        assert_eq!(
            expanded.routes["gpt-4o-mini"].max_output_tokens,
            Some(16_384)
        );
        assert_eq!(
            expanded.routes["gpt-6-luna"].max_output_tokens,
            Some(32_000)
        );
        for (name, route) in &expanded.routes {
            list.resolve(route, prices::today())
                .unwrap_or_else(|err| panic!("{name}: {err:#}"));
        }
        let quiet = starting_config(&list, false, &["anthropic"], &[]).unwrap();
        assert!(quiet.routes.keys().all(|name| name.starts_with("claude-")));
        assert!(serde_json::to_string(&quiet)
            .unwrap()
            .contains(r#""price_updates":false"#));
    }
}
