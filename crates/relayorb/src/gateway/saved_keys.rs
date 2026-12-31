//! Providers' keys that an admin entered in the dashboard. The ledger keeps them encrypted with the
//! admin key, and they stand in for variables that aren't set where the gateway runs.

use std::collections::BTreeMap;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

use super::{
    cloud::AwsAccount,
    config::{self, Config},
    db::{args, Db},
    hidden,
    ledger::Ledger,
    live::{Managed, KEY_PREFIX},
    people::{record, Actor},
    providers,
};
use crate::store::now_ms;

pub const KIND: &str = "provider_key";
const AWS: [&str; 2] = ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"];

/// Only what the settings in the dashboard may name, so that nothing else changes its meaning.
fn check_name(name: &str) -> Result<()> {
    const PREFIXES: [&str; 3] = [KEY_PREFIX, "RELAYORB_LOG_", "RELAYORB_GUARDRAIL_"];
    let is_plain = name
        .bytes()
        .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_');
    ensure!(
        is_plain
            && name.len() <= 100
            && (AWS.contains(&name)
                || PREFIXES.iter().any(|start| name.starts_with(start))
                || providers::all().any(|provider| provider.usual_key() == Some(name))),
        "{name} isn't a key that can be saved here. Use a provider's usual variable, such as \
         OPENAI_API_KEY, or a name that starts with {KEY_PREFIX}, RELAYORB_LOG_ or \
         RELAYORB_GUARDRAIL_"
    );
    Ok(())
}

pub fn save(ledger: &Ledger, actor: &Actor, file: &Config, name: &str, value: &str) -> Result<()> {
    let (name, sealed) = seal(file, name, value)?;
    ledger.write_as(actor, move |db, actor| put_down(db, actor, &name, &sealed))
}

/// Checks a key and encrypts it.
pub fn seal(file: &Config, name: &str, value: &str) -> Result<(String, String)> {
    check_name(name)?;
    let value = value.trim();
    ensure!(
        !value.is_empty()
            && value.len() <= 10_000
            && value.bytes().all(|byte| byte.is_ascii_graphic()),
        "a key is up to 10,000 letters, digits and signs, without spaces"
    );
    ensure!(
        config::set_outside(name).is_none(),
        "{name} is set where the gateway runs, and that one counts. Change it there"
    );
    hidden::use_key(file);
    Ok((name.to_owned(), hidden::seal_strictly(value)?))
}

/// Saves an encrypted key.
pub fn put_down(db: &mut Db, actor: &Actor, name: &str, sealed: &str) -> Result<()> {
    let known = Managed::read(db)?.keys.contains_key(name);
    db.execute(
        "INSERT INTO gateway_groups (kind, name, settings, created_ms) VALUES (?1,?2,?3,?4)
         ON CONFLICT (kind, name) DO UPDATE SET settings=excluded.settings, removed_ms=NULL",
        args![KIND, name, json!(sealed).to_string(), now_ms()],
    )?;
    let action = if known { "change" } else { "add" };
    record(
        db,
        actor.name(),
        &format!("{KIND}.{action}"),
        name,
        &json!({}),
    )
}

pub fn remove(ledger: &Ledger, actor: &Actor, file: &Config, name: &str) -> Result<()> {
    let is_aws = AWS.contains(&name);
    let has_role = || AwsAccount::for_stores(reqwest::Client::new()).is_ok();
    let needs = |route: &config::RouteSettings| {
        route.key_variable() == Some(name) || is_aws && route.uses_aws() && !has_role()
    };
    // Without it, the gateway wouldn't start again.
    if config::set_outside(name).is_none() {
        let route = file.routes.iter().find(|(_, route)| needs(route));
        let guardrails = &mut file.guardrails.iter();
        let guardrail = guardrails.find(|(_, it)| {
            it.key_variable() == Some(name) || is_aws && it.signs_for_aws() && !has_role()
        });
        let user = route.map(|(user, _)| user);
        let user = user.or(guardrail.map(|(user, _)| user));
        ensure!(
            user.is_none(),
            "{} in the config file needs {name}. Set it where the gateway runs first",
            user.map(String::as_str).unwrap_or_default()
        );
    }
    let name = name.to_owned();
    ledger.write_as(actor, move |db, actor| {
        ensure!(
            Managed::read(db)?.keys.contains_key(&name),
            "no key is saved as {name}"
        );
        db.execute(
            "UPDATE gateway_groups SET removed_ms=?3, settings='\"\"' WHERE kind=?1 AND name=?2",
            args![KIND, &name, now_ms()],
        )?;
        record(
            db,
            actor.name(),
            &format!("{KIND}.remove"),
            &name,
            &json!({}),
        )
    })
}

/// Makes the saved keys available under their names, in place of those that were there before.
pub fn take(managed: &Managed, previous: Option<&Managed>, warnings: &mut Vec<String>) {
    let mut open = BTreeMap::new();
    for (name, sealed) in &managed.keys {
        match hidden::open(sealed) {
            Ok(Some(value)) => {
                open.insert(name.clone(), value);
            }
            Ok(None) | Err(_) => warnings.push(format!(
                "The key saved as {name} can't be read, because the admin key has changed since. \
                 Enter it again."
            )),
        }
    }
    let gone = previous.into_iter().flat_map(|before| before.keys.keys());
    config::keep_saved(gone, open);
}

/// Which keys are saved, without what they are.
pub fn list(ledger: &Ledger) -> Result<Value> {
    let managed = ledger.read(Managed::read)?;
    let all = managed.keys.iter().map(|(name, sealed)| {
        json!({
            "name": name,
            "readable": hidden::open(sealed).is_ok(),
            "used": config::set_outside(name).is_none(),
        })
    });
    Ok(all.collect())
}

/// Reads a key from a terminal or a pipe, so that it doesn't end up in the shell's history.
pub fn ask(name: &str) -> Result<String> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password(format!("Key for {name} (hidden): "))
            .context("read the key");
    }
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("read the key")?;
    Ok(line)
}
