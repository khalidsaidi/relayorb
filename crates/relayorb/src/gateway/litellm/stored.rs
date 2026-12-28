//! Models that were added in LiteLLM's dashboard. Its database has them encrypted with the salt
//! key or, without one, the master key.

use std::{collections::BTreeMap, env};

use base64::{
    alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
    Engine,
};
use crypto_secretbox::{aead::Aead, KeyInit, XSalsa20Poly1305};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{section, text, Fields, Notes};

/// The namesakes in LiteLLM's settings.
const SALT_KEY: &str = "LITELLM_SALT_KEY";
const MASTER_KEY: &str = "LITELLM_MASTER_KEY";
const CREDENTIAL: &str = "litellm_credential_name";
/// A nonce and a tag, which every encrypted value has.
const LEAST_SEALED: usize = 24 + 16;

fn decode(text: &str) -> Option<Vec<u8>> {
    let config =
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent);
    [alphabet::URL_SAFE, alphabet::STANDARD]
        .iter()
        .find_map(|letters| GeneralPurpose::new(letters, config).decode(text).ok())
}

/// The text inside an encrypted value. None if it isn't one, or was made with another key.
fn open(value: &str, key: &str) -> Option<String> {
    let key: [u8; 32] = Sha256::digest(key.as_bytes()).into();
    let plain = if let Some(sealed) = value.strip_prefix("v2:gcm:") {
        let mut sealed = decode(sealed)?;
        let nonce = Nonce::try_assume_unique_for_key(sealed.get(..12)?).ok()?;
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &key).ok()?);
        let plain = key
            .open_within(nonce, Aad::empty(), &mut sealed, 12..)
            .ok()?;
        plain.to_vec()
    } else {
        let sealed = decode(value).filter(|sealed| sealed.len() >= LEAST_SEALED)?;
        let (nonce, sealed) = sealed.split_at(24);
        let cipher = XSalsa20Poly1305::new(&key.into());
        cipher.decrypt(nonce.into(), sealed).ok()?
    };
    String::from_utf8(plain).ok()
}

fn is_sealed(value: &str) -> bool {
    value.starts_with("v2:gcm:") || decode(value).is_some_and(|it| it.len() >= LEAST_SEALED)
}

/// The key that LiteLLM encrypts with.
fn key(file: &Fields, variable: impl Fn(&str) -> Option<String>) -> Option<String> {
    let master = file
        .get("general_settings")
        .and_then(|settings| settings["master_key"].as_str());
    let master = master.and_then(|key| match key.strip_prefix("os.environ/") {
        Some(name) => variable(name),
        None => Some(key.to_owned()),
    });
    variable(SALT_KEY)
        .or(master)
        .or_else(|| variable(MASTER_KEY))
}

pub(super) fn from_environment(file: &Fields) -> Option<String> {
    key(file, |name| {
        env::var(name).ok().filter(|value| !value.is_empty())
    })
}

/// Reads each encrypted value. What isn't encrypted stays as it is.
fn open_all(fields: &mut Fields, key: Option<&str>) {
    for value in fields.values_mut() {
        let opened = value.as_str().zip(key).and_then(|(it, key)| open(it, key));
        if let Some(opened) = opened {
            *value = opened.into();
        }
    }
}

/// Adds the models of the database to those of the file, and puts shared credentials where they
/// are used.
pub(super) fn add(
    file: &mut Fields,
    models: Vec<Fields>,
    credentials: Vec<Fields>,
    key: Option<&str>,
    notes: &mut Notes,
) {
    let mut known: BTreeMap<String, Fields> = BTreeMap::new();
    let listed = match file.shift_remove("credential_list") {
        Some(Value::Array(listed)) => listed,
        _ => Vec::new(),
    };
    let listed = listed.into_iter().filter_map(|entry| match entry {
        Value::Object(entry) => Some(entry),
        _ => None,
    });
    let listed = listed.map(|entry| (entry, false));
    let stored = credentials.into_iter().map(|entry| (entry, true));
    for (mut entry, is_stored) in listed.chain(stored) {
        if let Some(name) = text(&mut entry, "credential_name") {
            let mut values = section(&mut entry, "credential_values");
            open_all(&mut values, key);
            let before = values.len();
            values.retain(|_, value| {
                !value.as_str().is_some_and(|value| {
                    value.starts_with("v2:gcm:") || is_stored && is_sealed(value)
                })
            });
            if values.len() < before {
                notes.add(
                    "shared credentials",
                    &name,
                    "are encrypted, and couldn't be read. Set LITELLM_SALT_KEY, or \
                     LITELLM_MASTER_KEY if there is no salt key, to what LiteLLM has, and import again",
                );
            }
            known.insert(name, values);
        }
    }

    let mut all = match file.shift_remove("model_list") {
        Some(Value::Array(all)) => all,
        Some(other) => {
            // The usual way says what is wrong.
            file.insert("model_list".into(), other);
            return;
        }
        None => Vec::new(),
    };
    let (mut unread, mut blocked, mut of_teams) = (Vec::new(), Vec::new(), Vec::new());
    for mut row in models {
        let Some(name) = text(&mut row, "model_name") else {
            continue;
        };
        let info = section(&mut row, "model_info");
        if let Some(team) = info.get("team_id").and_then(Value::as_str) {
            let public = info.get("team_public_model_name").and_then(Value::as_str);
            of_teams.push(format!("{} of {team}", public.unwrap_or(&name)));
            continue;
        }
        if row.get("blocked") == Some(&json!(true)) {
            blocked.push(name);
            continue;
        }
        let mut params = section(&mut row, "litellm_params");
        open_all(&mut params, key);
        // Without it, nothing else is of use.
        if params
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(is_sealed)
        {
            unread.push(name);
            continue;
        }
        // The dashboard also saves every switch that is off.
        params.retain(|_, value| !value.is_null() && *value != false);
        all.push(json!({"model_name":name,"litellm_params":params,"model_info":info}));
    }
    for entry in &mut all {
        let Some(params) = entry["litellm_params"].as_object_mut() else {
            continue;
        };
        let Some(name) = text(params, CREDENTIAL) else {
            continue;
        };
        match known.get(&name) {
            Some(values) => {
                for (field, value) in values {
                    params.insert(field.clone(), value.clone());
                }
            }
            None => notes.add(
                "shared credentials",
                &name,
                "weren't found, so models that use them need their key set by hand",
            ),
        }
    }
    if !all.is_empty() {
        file.insert("model_list".into(), all.into());
    }

    let mut note = |what: &str, names: Vec<String>, why: &str| {
        if !names.is_empty() {
            notes.add(what, &names.join(", "), why);
        }
    };
    note(
        "models added in LiteLLM's dashboard",
        unread,
        "are encrypted there, and couldn't be read. Set LITELLM_SALT_KEY, or LITELLM_MASTER_KEY if \
         there is no salt key, to what LiteLLM has, and import again",
    );
    note(
        "models that are blocked in LiteLLM",
        blocked,
        "were left out",
    );
    note(
        "models that belong to one team",
        of_teams,
        "were left out, because other keys could use them here. Add them, and allow them to the team",
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    // Made with PyNaCl and Python's cryptography, as LiteLLM does it.
    const KEY: &str = "sk-salt-for-tests";
    const BOX: &str =
        "NfPbLV1l_yvvgzhIDSDXR008jLH6ijvhu22qww5OG_jXvrJRe0HOqeJWOnLlihM0DRbIez95zsil";
    const GCM: &str = "v2:gcm:qmplfNexCOGGtTY3L_pEONQgzhLLC8RzKrHpqjzTPIq-41KlWkhQRe9H58Io";

    #[test]
    fn both_kinds_of_encryption_are_read() {
        for sealed in [BOX, GCM] {
            assert_eq!(open(sealed, KEY).as_deref(), Some("openai/gpt-6-luna"));
            assert_eq!(open(sealed, "sk-another"), None);
            assert!(is_sealed(sealed));
        }
        assert!(!is_sealed("openai/gpt-6-luna"));
        for broken in ["", "*", "v2:gcm:", "v2:gcm:AAAA"] {
            assert_eq!(open(broken, KEY), None);
        }
    }

    #[test]
    fn the_salt_key_comes_before_the_master_key() {
        let file = json!({"general_settings":{"master_key":"os.environ/MINE"}});
        let file = file.as_object().unwrap();
        let all = |name: &str| Some(name.to_owned());
        assert_eq!(key(file, all).as_deref(), Some(SALT_KEY));
        let no_salt = |name: &str| (name != SALT_KEY).then(|| name.to_owned());
        assert_eq!(key(file, no_salt).as_deref(), Some("MINE"));
        assert_eq!(key(&Fields::new(), no_salt).as_deref(), Some(MASTER_KEY));
    }

    #[test]
    fn stored_models_join_those_of_the_file() {
        let row = |value: Value| value.as_object().unwrap().clone();
        let mut file = row(json!({"credential_list":[{"credential_name":"mine",
            "credential_values":{"api_key":"sk-of-file"}}],
            "model_list":[{"model_name":"a","litellm_params":{"model":"openai/a",
                "litellm_credential_name":"mine"}}]}));
        let models = vec![
            row(
                json!({"model_name":"b","litellm_params":{"model":BOX,"rpm":5,"api_base":null,
                "litellm_credential_name":"theirs"},"model_info":{"id":"1"}}),
            ),
            row(json!({"model_name":"c","blocked":true,"litellm_params":{"model":GCM}})),
            row(json!({"model_name":"d","model_info":{"team_id":"t"},
                "litellm_params":{"model":GCM}})),
        ];
        let shared = || {
            vec![row(
                json!({"credential_name":"theirs","credential_values":{"api_key":GCM}}),
            )]
        };
        let mut again = file.clone();
        let mut notes = Notes::default();
        add(&mut file, models.clone(), shared(), Some(KEY), &mut notes);
        let list = file["model_list"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["litellm_params"]["api_key"], "sk-of-file");
        assert_eq!(
            list[1]["litellm_params"],
            json!({"model":"openai/gpt-6-luna","rpm":5,"api_key":"openai/gpt-6-luna"})
        );
        // Without the key, those of the file still come.
        add(&mut again, models, shared(), None, &mut notes);
        assert_eq!(again["model_list"].as_array().unwrap().len(), 1);

        // What can't be read is no key.
        let mut file = row(json!({"model_list":[{"model_name":"a",
            "litellm_params":{"model":"openai/a","litellm_credential_name":"theirs"}}]}));
        let mut notes = Notes::default();
        add(&mut file, Vec::new(), shared(), None, &mut notes);
        let params = &file["model_list"][0]["litellm_params"];
        assert_eq!(params, &json!({"model":"openai/a"}));
    }
}
