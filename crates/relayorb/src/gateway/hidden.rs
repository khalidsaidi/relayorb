//! Keeps what people type into the headers of servers, routes and guardrails out of the
//! dashboard's answers, the audit log and, with an admin key, the database and its backups.

use std::sync::{Mutex, PoisonError};

use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{Map, Value};

use super::{
    config::{self, Config},
    mcp::{settings::variables, vault::Vault},
    start,
};

/// What takes the place of a value that nobody gets to see again.
pub const HIDDEN: &str = "********";
const SEALED: &str = "sealed:";
const PLACE: &str = "header";

/// The admin keys that this process knows. More than one only while tests run.
static KEYS: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn known() -> Vec<String> {
    KEYS.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

pub(super) fn remember(key: String) {
    let mut keys = KEYS.lock().unwrap_or_else(PoisonError::into_inner);
    keys.retain(|other| *other != key);
    keys.insert(0, key);
}

/// Takes the admin key for this, unless it lasts only until the gateway stops.
pub fn use_key(config: &Config) {
    let named = config.admin_key_env.as_deref().unwrap_or(start::ADMIN_KEY);
    let key = config::variable(start::ADMIN_KEY).or_else(|| config::variable(named));
    if let Some(key) = key {
        remember(key);
    }
}

fn seal(value: &str) -> Result<String> {
    let Some(key) = known().into_iter().next() else {
        return Ok(value.to_owned());
    };
    let sealed = Vault::new(&key)?.seal(PLACE, &value)?;
    Ok(format!("{SEALED}{}", STANDARD.encode(sealed)))
}

/// Like `seal`, for what must not be saved in the clear.
pub fn seal_strictly(value: &str) -> Result<String> {
    ensure!(
        !known().is_empty(),
        "saved keys are encrypted with the admin key, and this gateway has none that lasts. Name \
         its variable as admin_key_env in the config"
    );
    seal(value)
}

/// The value itself, if this is one that `seal` made.
pub fn open(value: &str) -> Result<Option<String>> {
    let Some(sealed) = value.strip_prefix(SEALED) else {
        return Ok(None);
    };
    let sealed = STANDARD
        .decode(sealed)
        .context("a saved header is damaged")?;
    for key in known() {
        if let Ok(value) = Vault::new(&key)?.open(PLACE, &sealed) {
            return Ok(Some(value));
        }
    }
    bail!("the admin key has changed since a header was saved. Enter the header again")
}

/// Whether a value may have a secret in it, and not only the names of variables with a word such
/// as `Bearer` in front.
fn is_literal(value: &str) -> bool {
    const PLAIN: [&str; 6] = ["", "apikey", "basic", "bearer", "key", "token"];
    let Ok(names) = variables(value) else {
        return true;
    };
    let mut rest = value.to_owned();
    for name in &names {
        rest = rest.replacen(&format!("${{{name}"), " ", 1);
    }
    names.is_empty()
        || rest
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| !PLAIN.contains(&word.to_ascii_lowercase().as_str()))
}

fn headers(settings: &mut Value) -> Option<&mut Map<String, Value>> {
    settings.get_mut("headers")?.as_object_mut()
}

/// Puts the placeholder where a saved value is sealed, so that saving the settings again keeps it.
pub fn hide_saved(headers: &mut std::collections::BTreeMap<String, String>) {
    for value in headers.values_mut() {
        if value.starts_with(SEALED) {
            HIDDEN.clone_into(value);
        }
    }
}

/// Settings as admins see them.
pub fn hide(mut settings: Value) -> Value {
    for value in headers(&mut settings).into_iter().flat_map(Map::values_mut) {
        if value.as_str().is_some_and(is_literal) {
            *value = HIDDEN.into();
        }
    }
    settings
}

/// Settings as everyone who reads the audit log sees them, where addresses can hold secrets too.
pub fn for_log(settings: Value) -> Value {
    let mut settings = hide(settings);
    for name in ["url", "base_url", "openapi", "card_url"] {
        let Some(place) = settings.get_mut(name) else {
            continue;
        };
        let address = place.as_str().filter(|place| place.contains("://"));
        if let Some(address) = address.map(super::mcp::address) {
            *place = address.into();
        }
    }
    settings
}

/// The detail of an entry in the audit log, with the settings before and after a change.
pub fn in_audit(mut detail: Value) -> Value {
    for name in ["before", "after"] {
        if let Some(settings) = detail.get_mut(name) {
            *settings = for_log(settings.take());
        }
    }
    detail
}

/// Takes the values that weren't changed from the settings before, and seals the new ones.
pub fn settle(before: Option<&Value>, after: &mut Value) -> Result<()> {
    const PLACES: [&str; 6] = [
        "url", "base_url", "openapi", "provider", "card_url", "search",
    ];
    let is_same_server =
        before.is_some_and(|before| PLACES.iter().all(|name| before[*name] == after[*name]));
    for (name, value) in headers(after).into_iter().flatten() {
        let Some(text) = value.as_str() else {
            continue;
        };
        ensure!(
            !text.starts_with(SEALED),
            "the header {name} can't start with {SEALED}"
        );
        if text == HIDDEN {
            let earlier = before
                .map(|before| &before["headers"][name.as_str()])
                .filter(|earlier| earlier.is_string())
                .with_context(|| format!("enter a value for the header {name}"))?;
            // Whoever could send it elsewhere could read it.
            ensure!(
                is_same_server,
                "the address has changed, so enter the header {name} again"
            );
            let earlier = earlier.as_str().unwrap_or_default();
            *value = match earlier.starts_with(SEALED) || !is_literal(earlier) {
                true => earlier.into(),
                false => seal(earlier)?.into(),
            };
        } else if is_literal(text) {
            *value = seal(text)?.into();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_typed_header_is_sealed_hidden_and_kept() {
        remember("an admin key of at least 32 letters".to_owned());
        let typed = json!({"url":"https://a.example/mcp?key=k","headers":
            {"Authorization":"Bearer top-secret","X-Team":"${RELAYORB_MCP_TEAM}"}});
        let mut saved = typed.clone();
        settle(None, &mut saved).unwrap();
        assert!(!saved.to_string().contains("top-secret"));
        let sealed = saved["headers"]["Authorization"].as_str().unwrap();
        assert_eq!(open(sealed).unwrap().unwrap(), "Bearer top-secret");
        assert_eq!(saved["headers"]["X-Team"], "${RELAYORB_MCP_TEAM}");

        let shown = hide(saved.clone());
        assert_eq!(shown["headers"]["Authorization"], HIDDEN);
        assert_eq!(shown["url"], typed["url"]);
        let logged = for_log(saved.clone()).to_string();
        assert!(
            !logged.contains("key=k") && !logged.contains("sealed"),
            "{logged}"
        );

        assert!(is_literal("${RELAYORB_MCP_TOKEN:-sk-live-abcdefgh}"));
        assert!(is_literal("${RELAYORB_MCP_TOKEN:-hunter2}"));
        assert!(is_literal("${RELAYORB_MCP_TEAM}:ab12-cd34"));
        assert!(is_literal("session=0123456789; team=${TEAM}"));
        assert!(!is_literal("Bearer ${RELAYORB_MCP_A_LONG_NAME}"));

        // Saving the form again changes nothing, and another address doesn't get the token.
        let mut again = shown.clone();
        settle(Some(&saved), &mut again).unwrap();
        assert_eq!(again, saved);
        let mut moved = shown.clone();
        moved["url"] = json!("https://b.example/mcp");
        let refused = settle(Some(&saved), &mut moved).unwrap_err().to_string();
        assert!(refused.contains("again"), "{refused}");
        assert!(settle(None, &mut shown.clone()).is_err());
        assert!(settle(None, &mut saved.clone()).is_err());
    }
}
