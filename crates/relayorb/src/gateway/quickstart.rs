//! Builds a first config from the provider keys in the environment.

use std::{collections::BTreeMap, env, fs, io::Write, path::Path};

use anyhow::{ensure, Context, Result};
use serde_json::json;

use super::{
    config::Config,
    ledger::Ledger,
    prices::{self, List},
};

/// Providers, their key variables and the longest reply to allow. The models' own limits are
/// higher, and every request without a limit of its own would hold funds for all of it.
const PROVIDERS: [(&str, &str, u32); 2] = [
    ("openai", "OPENAI_API_KEY", 32_000),
    ("anthropic", "ANTHROPIC_API_KEY", 64_000),
];

/// Sets up the listed lineup of each provider whose key variable `has_key` finds.
pub fn starting_config(
    list: &List,
    price_updates: bool,
    has_key: impl Fn(&str) -> bool,
) -> Result<Config> {
    let mut routes = BTreeMap::new();
    for (provider, key_env, longest_reply) in PROVIDERS {
        let Some(listed) = list.providers.get(provider).filter(|_| has_key(key_env)) else {
            continue;
        };
        for model in &listed.quickstart {
            let Some(limit) = listed.max_output_tokens(model) else {
                continue;
            };
            routes.insert(
                model,
                json!({
                    "provider": provider,
                    "model": model,
                    "key_env": key_env,
                    "max_output_tokens": limit.min(longest_reply),
                }),
            );
        }
    }
    ensure!(
        !routes.is_empty(),
        "set OPENAI_API_KEY or ANTHROPIC_API_KEY, or write a config for another provider"
    );
    let config: Config =
        serde_json::from_value(json!({"price_updates":price_updates,"routes":routes}))?;
    config.validate()?;
    Ok(config)
}

/// Writes a config with today's models.
pub async fn write(path: &Path, db: &Path, price_updates: bool) -> Result<()> {
    let has_key = |name: &str| env::var(name).is_ok_and(|key| !key.is_empty());
    let ledger = Ledger::open(db)?;
    // Without a key this stops here, before any request.
    let config = starting_config(&List::current(&ledger, None)?, price_updates, has_key)?;
    if prices::due(&config, &ledger)? {
        if let Err(err) = prices::refresh_unattended(&config, &ledger).await {
            eprintln!("Using the last good prices: {err:#}");
        }
    }
    let config = starting_config(&List::current(&ledger, None)?, price_updates, has_key)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))?;
    file.write_all(serde_json::to_string_pretty(&config)?.as_bytes())?;
    file.write_all(b"\n")?;
    eprintln!("Wrote {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_configs_are_valid_and_match_the_keys_present() {
        let list = List::shipped();
        let both = starting_config(&list, true, |_| true).unwrap();
        assert!(both.routes.len() >= 2);
        assert!(both.listen.ip().is_loopback());
        for settings in both.routes.values() {
            assert!(settings.prices.is_none());
            list.resolve(settings, prices::today()).unwrap();
        }
        let claude = starting_config(&list, true, |name| name == "ANTHROPIC_API_KEY").unwrap();
        assert!(claude.routes.keys().all(|name| name.starts_with("claude-")));
        assert!(starting_config(&list, true, |_| false).is_err());
        let text = serde_json::to_string(&both).unwrap();
        assert!(!text.contains("price_updates"));
        let again: Config = serde_json::from_str(&text).unwrap();
        again.validate().unwrap();
        let quiet = starting_config(&list, false, |_| true).unwrap();
        assert!(serde_json::to_string(&quiet)
            .unwrap()
            .contains(r#""price_updates":false"#));
    }
}
