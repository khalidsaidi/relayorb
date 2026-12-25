//! Writes a starting configuration from the provider keys in the environment.

use std::{collections::BTreeMap, env, fs, io::Write, net::SocketAddr, path::Path};

use anyhow::{ensure, Context, Result};
use serde_json::json;

use super::config::Config;

struct Preset {
    model: &'static str,
    max_output_tokens: u32,
    input: i64,
    output: i64,
    cache_read: i64,
    cache_write: i64,
    /// The one-hour price for Claude and the 12-hour price for OpenAI.
    cache_write_long: i64,
    /// Input threshold, then the same five prices in the same order.
    long: Option<(u32, [i64; 5])>,
}

const fn preset(model: &'static str, max_output_tokens: u32, prices: [i64; 5]) -> Preset {
    let [input, output, cache_read, cache_write, cache_write_long] = prices;
    Preset {
        model,
        max_output_tokens,
        input,
        output,
        cache_read,
        cache_write,
        cache_write_long,
        long: None,
    }
}

const fn long(mut preset: Preset, above: u32, prices: [i64; 5]) -> Preset {
    preset.long = Some((above, prices));
    preset
}

/// Prices in USD micros per million tokens, checked on 2026-12-25 against
/// https://developers.openai.com/api/docs/pricing.
#[rustfmt::skip]
const OPENAI: [Preset; 4] = [
    long(preset("gpt-6.3-astra", 32_000, [8_000_000, 40_000_000, 400_000, 10_000_000, 20_000_000]),
        272_000, [16_000_000, 60_000_000, 800_000, 20_000_000, 40_000_000]),
    long(preset("gpt-6.2-sol", 64_000, [2_000_000, 10_000_000, 100_000, 2_500_000, 5_000_000]),
        272_000, [4_000_000, 15_000_000, 200_000, 5_000_000, 10_000_000]),
    long(preset("gpt-6.1-terra", 64_000, [1_000_000, 5_000_000, 50_000, 1_250_000, 2_500_000]),
        272_000, [2_000_000, 7_500_000, 100_000, 2_500_000, 5_000_000]),
    long(preset("gpt-6-luna", 64_000, [100_000, 500_000, 10_000, 125_000, 250_000]),
        272_000, [200_000, 750_000, 20_000, 250_000, 500_000]),
];

/// Checked on 2026-12-25 against https://platform.claude.com/docs/en/about-claude/pricing.
#[rustfmt::skip]
const ANTHROPIC: [Preset; 3] = [
    preset("claude-opus-5-6", 64_000, [4_000_000, 20_000_000, 200_000, 5_000_000, 8_000_000]),
    preset("claude-sonnet-5-6", 64_000, [2_000_000, 10_000_000, 100_000, 2_500_000, 4_000_000]),
    long(preset("claude-haiku-5-5", 64_000, [100_000, 500_000, 10_000, 125_000, 200_000]),
        100_000, [500_000, 2_500_000, 50_000, 625_000, 1_000_000]),
];

const PROVIDERS: [(&str, &str, u32, &[Preset]); 2] = [
    ("openai", "OPENAI_API_KEY", 1_050_000, &OPENAI),
    ("anthropic", "ANTHROPIC_API_KEY", 1_000_000, &ANTHROPIC),
];

fn prices(values: [i64; 5]) -> serde_json::Value {
    json!({
        "input_micros_per_million": values[0],
        "output_micros_per_million": values[1],
        "cache_read_micros_per_million": values[2],
        "cache_write_micros_per_million": values[3],
        "cache_write_1h_micros_per_million": values[4],
    })
}

/// Builds a config for the providers whose key variable `has_key` finds.
pub fn starting_config(has_key: impl Fn(&str) -> bool) -> Result<Config> {
    let mut routes = BTreeMap::new();
    for (provider, key_env, context_tokens, presets) in PROVIDERS {
        if !has_key(key_env) {
            continue;
        }
        for preset in presets {
            let mut table = prices([
                preset.input,
                preset.output,
                preset.cache_read,
                preset.cache_write,
                preset.cache_write_long,
            ]);
            if let Some((above, values)) = preset.long {
                table["long_context"] = prices(values);
                table["long_context"]["above_input_tokens"] = above.into();
            }
            routes.insert(
                preset.model,
                json!({
                    "provider": provider,
                    "model": preset.model,
                    "key_env": key_env,
                    "context_tokens": context_tokens,
                    "max_output_tokens": preset.max_output_tokens,
                    "prices": table,
                }),
            );
        }
    }
    ensure!(
        !routes.is_empty(),
        "set OPENAI_API_KEY or ANTHROPIC_API_KEY, or write a config for another provider"
    );
    let config: Config = serde_json::from_value(json!({"routes":routes}))?;
    config.validate()?;
    Ok(config)
}

/// Reads the config, first writing one if the file doesn't exist.
pub fn load(path: &Path, listen: Option<SocketAddr>, allow_remote: bool) -> Result<Config> {
    if !path.exists() {
        let config = starting_config(|name| env::var(name).is_ok_and(|key| !key.is_empty()))?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .with_context(|| format!("create {}", path.display()))?;
        file.write_all(serde_json::to_string_pretty(&config)?.as_bytes())?;
        file.write_all(b"\n")?;
        eprintln!("Wrote {}", path.display());
    }
    Config::read_with(path, listen, allow_remote)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starting_configs_are_valid_and_match_the_keys_present() {
        let both = starting_config(|_| true).unwrap();
        assert_eq!(both.routes.len(), 7);
        assert!(both.listen.ip().is_loopback());
        let claude = starting_config(|name| name == "ANTHROPIC_API_KEY").unwrap();
        assert!(claude.routes.keys().all(|name| name.starts_with("claude-")));
        assert!(starting_config(|_| false).is_err());
        let text = serde_json::to_string(&both).unwrap();
        let again: Config = serde_json::from_str(&text).unwrap();
        again.validate().unwrap();
    }
}
