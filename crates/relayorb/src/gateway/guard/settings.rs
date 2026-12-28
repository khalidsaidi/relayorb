//! Guardrails as the config file and the dashboard describe them.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    outside::hosted::{AZURE_CHECKS, HARMS},
    patterns::{ON_REQUEST, PERSONAL, SECRETS},
    walk::Place,
};
use crate::gateway::mcp::settings::variables;

/// The start of the names of variables that a guardrail from the dashboard may send somewhere.
pub const KEY_PREFIX: &str = "RELAYORB_GUARDRAIL_";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    PersonalData,
    Secrets,
    PromptAttacks,
    Words,
    Tools,
    Moderation,
    Presidio,
    /// A guardrail of Amazon Bedrock's, for the models of any provider.
    Bedrock,
    /// Lakera Guard, now of Check Point.
    Lakera,
    AzureContentSafety,
    /// Google's.
    ModelArmor,
    Service,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Refuses the request, or ends the answer.
    Block,
    /// Puts a stand-in there, such as `[EMAIL_K7QD]`.
    Mask,
    /// Only takes note.
    Log,
    Off,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Sensitivity {
    Low,
    #[default]
    Normal,
    High,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IfDown {
    #[default]
    Block,
    Allow,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Guardrail {
    #[serde(rename = "type")]
    pub kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Runs only for the keys, teams, users and requests that name it. Others run for everyone.
    #[serde(default, skip_serializing_if = "is_default")]
    pub optional: bool,
    /// Teams and users that it leaves alone, such as `team:legal` or `user:ana`. A request can
    /// still ask for it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub except: Vec<String>,
    /// Others that run whenever this one does, so that one name can stand for several.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    /// What it reads. Each type has its own default.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check: Vec<Place>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<Action>,
    /// Other actions for certain kinds of data, such as `{"credit_card": "block"}`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub actions: BTreeMap<String, Action>,
    /// Looks for these kinds of data and no others.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    /// Whether answers get back what was masked in their prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restore: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<String>,
    /// Regular expressions, by a name of your choice.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub patterns: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitivity: Option<Sensitivity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_tools: Vec<String>,
    /// What a tool's arguments must look like: tool, then argument, then a regular expression.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub arguments: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// Sent to a service with each call. `${NAME}` stands for an environment variable.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u32>,
    /// What happens to requests while the service can't answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_down: Option<IfDown>,
    /// What happens to realtime sessions, `pass_through` requests and texts sent as token numbers,
    /// which no guardrail can read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_unreadable: Option<IfDown>,
    /// Passed to the service as it is.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub settings: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// How sure moderation has to be, by category, from 0 to 1.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub thresholds: BTreeMap<String, f64>,
    /// The project at Lakera or Google.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Which guardrail of Bedrock's it is, or which template of Model Armor's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guardrail_id: Option<String>,
    /// `DRAFT` unless it says otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_score: Option<f64>,
}

impl Kind {
    /// The kinds of data that this type knows.
    pub fn knows(self) -> BTreeSet<&'static str> {
        match self {
            Self::PersonalData => PERSONAL.iter().map(|pattern| pattern.kind).collect(),
            Self::Secrets => SECRETS.iter().map(|pattern| pattern.kind).collect(),
            _ => BTreeSet::new(),
        }
    }

    pub fn name(self) -> String {
        let name = serde_json::to_value(self).ok();
        name.and_then(|name| Some(name.as_str()?.to_owned()))
            .unwrap_or_default()
    }

    /// Whether another program does the work.
    pub fn is_outside(self) -> bool {
        matches!(
            self,
            Self::Moderation
                | Self::Presidio
                | Self::Bedrock
                | Self::Lakera
                | Self::AzureContentSafety
                | Self::ModelArmor
                | Self::Service
        )
    }
}

impl Guardrail {
    /// Whether it uses the gateway's AWS credentials.
    pub fn signs_for_aws(&self) -> bool {
        self.kind == Kind::Bedrock && self.key_env.is_none()
    }

    /// The variable with its key: its own, or the usual one of the service.
    pub fn key_variable(&self) -> Option<&str> {
        self.key_env.as_deref().or(match self.kind {
            // Without an address of its own, this is OpenAI.
            Kind::Moderation if self.url.is_none() => Some("OPENAI_API_KEY"),
            Kind::Lakera => Some("LAKERA_API_KEY"),
            Kind::AzureContentSafety => Some("CONTENT_SAFETY_KEY"),
            _ => None,
        })
    }

    pub fn places(&self) -> Vec<Place> {
        use Place::{Answers, Prompts, ToolCalls, ToolResults};
        if !self.check.is_empty() {
            return self.check.clone();
        }
        match self.kind {
            Kind::PersonalData | Kind::Secrets | Kind::PromptAttacks | Kind::Presidio => {
                vec![Prompts, ToolResults]
            }
            Kind::Moderation => vec![Prompts, Answers],
            Kind::Lakera | Kind::AzureContentSafety | Kind::ModelArmor => {
                vec![Prompts, ToolResults, Answers]
            }
            Kind::Tools => vec![ToolCalls],
            Kind::Words | Kind::Bedrock | Kind::Service => {
                vec![Prompts, ToolResults, Answers, ToolCalls]
            }
        }
    }

    pub fn main_action(&self) -> Action {
        self.action.unwrap_or(match self.kind {
            Kind::PersonalData | Kind::Secrets | Kind::Presidio | Kind::ModelArmor => Action::Mask,
            _ => Action::Block,
        })
    }

    /// Whether it only judges what people and models say, so that the operator's instructions are
    /// none of its business. Those that hide data read them, too.
    pub fn only_judges(&self) -> bool {
        match self.kind {
            Kind::Moderation | Kind::AzureContentSafety => true,
            Kind::Lakera | Kind::ModelArmor => self.main_action() != Action::Mask,
            _ => false,
        }
    }

    /// Whether it hides data in the operator's instructions, and doesn't judge them.
    pub fn only_hides_in_system(&self) -> bool {
        matches!(self.kind, Kind::Lakera | Kind::ModelArmor) && !self.only_judges()
    }

    /// What to do about one kind of data.
    pub fn action_for(&self, kind: &str) -> Action {
        if let Some(action) = self.actions.get(kind) {
            return *action;
        }
        let wanted = match self.only.is_empty() {
            true => !ON_REQUEST.contains(&kind),
            false => self.only.iter().any(|only| only == kind),
        };
        if wanted {
            self.main_action()
        } else {
            Action::Off
        }
    }

    pub fn validate(&self, name: &str) -> Result<()> {
        self.check_all(name)
            .with_context(|| format!("the guardrail {name}"))
    }

    fn check_all(&self, name: &str) -> Result<()> {
        use Kind::{
            AzureContentSafety, Bedrock, Lakera, ModelArmor, Moderation, PersonalData, Presidio,
            PromptAttacks, Secrets, Service, Tools, Words,
        };
        ensure!(
            crate::gateway::keys::valid_name(name),
            "a name needs 1 to 64 letters, digits, dots, dashes or underscores"
        );
        for one in &self.except {
            let name = one.strip_prefix("team:").or(one.strip_prefix("user:"));
            ensure!(
                name.is_some_and(|name| !name.is_empty()),
                "except lists teams and users, such as team:legal or user:ana"
            );
        }
        ensure!(
            self.except.is_empty() || !self.optional,
            "an optional guardrail runs only for those that name it, so except has no meaning"
        );
        let own: [(&str, bool, &[Kind]); 21] = [
            (
                "action",
                self.action.is_some(),
                &[
                    PersonalData,
                    Secrets,
                    PromptAttacks,
                    Words,
                    Tools,
                    Moderation,
                    Presidio,
                    Bedrock,
                    Lakera,
                    AzureContentSafety,
                    ModelArmor,
                    Service,
                ],
            ),
            (
                "actions",
                !self.actions.is_empty(),
                &[PersonalData, Secrets, Presidio],
            ),
            (
                "only",
                !self.only.is_empty(),
                &[PersonalData, Secrets, Presidio, AzureContentSafety],
            ),
            (
                "restore",
                self.restore.is_some(),
                &[PersonalData, Secrets, Presidio, Words],
            ),
            ("words", !self.words.is_empty(), &[Words]),
            ("patterns", !self.patterns.is_empty(), &[Words]),
            ("sensitivity", self.sensitivity.is_some(), &[PromptAttacks]),
            ("allowed_tools", self.allowed_tools.is_some(), &[Tools]),
            ("blocked_tools", !self.blocked_tools.is_empty(), &[Tools]),
            ("arguments", !self.arguments.is_empty(), &[Tools]),
            (
                "url",
                self.url.is_some(),
                &[
                    Moderation,
                    Presidio,
                    Bedrock,
                    Lakera,
                    AzureContentSafety,
                    ModelArmor,
                    Service,
                ],
            ),
            (
                "key_env",
                self.key_env.is_some(),
                &[
                    Moderation,
                    Presidio,
                    Bedrock,
                    Lakera,
                    AzureContentSafety,
                    ModelArmor,
                    Service,
                ],
            ),
            ("headers", !self.headers.is_empty(), &[Presidio, Service]),
            (
                "timeout_seconds",
                self.timeout_seconds.is_some(),
                &[
                    Moderation,
                    Presidio,
                    Bedrock,
                    Lakera,
                    AzureContentSafety,
                    ModelArmor,
                    Service,
                ],
            ),
            (
                "if_down",
                self.if_down.is_some(),
                &[
                    Moderation,
                    Presidio,
                    Bedrock,
                    Lakera,
                    AzureContentSafety,
                    ModelArmor,
                    Service,
                ],
            ),
            (
                "settings",
                !self.settings.is_empty(),
                &[Service, AzureContentSafety],
            ),
            ("model", self.model.is_some(), &[Moderation]),
            (
                "guardrail_id",
                self.guardrail_id.is_some(),
                &[Bedrock, ModelArmor],
            ),
            ("region", self.region.is_some(), &[Bedrock, ModelArmor]),
            ("project", self.project.is_some(), &[Lakera, ModelArmor]),
            (
                "thresholds",
                !self.thresholds.is_empty(),
                &[Moderation, AzureContentSafety],
            ),
        ];
        let more: [(&str, bool, Kind); 3] = [
            ("version", self.version.is_some(), Bedrock),
            ("language", self.language.is_some(), Presidio),
            ("minimum_score", self.minimum_score.is_some(), Presidio),
        ];
        let misplaced = own
            .iter()
            .find(|(_, set, kinds)| *set && !kinds.contains(&self.kind))
            .map(|(field, ..)| field)
            .or_else(|| {
                let found = more
                    .iter()
                    .find(|(_, set, kind)| *set && *kind != self.kind);
                found.map(|(field, ..)| field)
            });
        if let Some(field) = misplaced {
            bail!("{field} has no meaning for the type {}", self.kind.name());
        }
        let known = self.kind.knows();
        let named = self.actions.keys().chain(&self.only);
        for kind in named.filter(|_| !known.is_empty()) {
            ensure!(
                known.contains(kind.as_str()),
                "{kind} isn't a kind of data that it knows. It knows {}",
                known.iter().copied().collect::<Vec<_>>().join(", ")
            );
        }
        ensure!(
            self.action != Some(Action::Off),
            "take it out of the config instead of turning its action off"
        );
        let can_mask = matches!(
            self.kind,
            PersonalData | Secrets | Words | Presidio | Lakera | ModelArmor
        );
        ensure!(
            can_mask || self.action != Some(Action::Mask),
            "the type {} can block or log, but it can't mask",
            self.kind.name()
        );
        for place in &self.check {
            let fits = match self.kind {
                Tools => *place == Place::ToolCalls,
                PromptAttacks => matches!(place, Place::Prompts | Place::ToolResults),
                _ => true,
            };
            ensure!(fits, "it can't check {}", serde_json::to_string(place)?);
        }
        let plain = |text: &Option<String>| {
            text.as_ref().is_some_and(|text| {
                !text.is_empty()
                    && text
                        .chars()
                        .all(|letter| letter.is_ascii_alphanumeric() || "-_".contains(letter))
            })
        };
        match self.kind {
            Words => {
                ensure!(
                    !self.words.is_empty() || !self.patterns.is_empty(),
                    "it needs words or patterns"
                );
                ensure!(
                    self.words.len() + self.patterns.len() <= 5_000,
                    "it can have at most 5,000 words and patterns"
                );
                for word in &self.words {
                    ensure!(
                        !word.trim().is_empty() && word.len() <= 200,
                        "each word needs 1 to 200 characters"
                    );
                }
                for (pattern, regex) in &self.patterns {
                    ensure!(regex.len() <= 1_000, "the pattern {pattern} is too long");
                    let regex = regex_automata::meta::Regex::new(regex).ok();
                    let regex = regex.with_context(|| {
                        format!("the pattern {pattern} is not a valid regular expression")
                    })?;
                    ensure!(
                        !regex.is_match(""),
                        "the pattern {pattern} matches an empty text, so it would match everything"
                    );
                }
            }
            Tools => {
                ensure!(
                    self.allowed_tools.is_some()
                        || !self.blocked_tools.is_empty()
                        || !self.arguments.is_empty(),
                    "it needs allowed_tools, blocked_tools or arguments"
                );
                for (argument, regex) in self.arguments.values().flatten() {
                    regex_automata::meta::Regex::new(regex)
                        .ok()
                        .with_context(|| {
                            format!("the argument {argument} has no valid regular expression")
                        })?;
                }
            }
            Bedrock => {
                ensure!(
                    plain(&self.guardrail_id),
                    "it needs guardrail_id, the ID that Bedrock shows"
                );
                ensure!(plain(&self.region), "it needs a region, such as us-east-1");
                ensure!(
                    self.version.is_none() || plain(&self.version),
                    "version is a number or DRAFT"
                );
            }
            ModelArmor => {
                for (field, value) in [
                    ("project", &self.project),
                    ("region", &self.region),
                    ("guardrail_id", &self.guardrail_id),
                ] {
                    ensure!(
                        plain(value),
                        "it needs {field}: the project, the region such as us-central1, and the \
                         template's ID as guardrail_id"
                    );
                }
            }
            AzureContentSafety => {
                ensure!(
                    self.url.is_some(),
                    "it needs the url of your resource, such as \
                     https://NAME.cognitiveservices.azure.com"
                );
                for check in &self.only {
                    ensure!(
                        AZURE_CHECKS.contains(&check.as_str()),
                        "only can be harm or prompt_attacks"
                    );
                }
                for harm in self.thresholds.keys() {
                    ensure!(
                        HARMS.contains(&harm.as_str()),
                        "thresholds can be about {}",
                        HARMS.join(", ")
                    );
                }
            }
            Presidio | Service => {
                ensure!(self.url.is_some(), "it needs the url of the service");
            }
            _ => {}
        }
        if let Some(url) = &self.url {
            let url = reqwest::Url::parse(url).context("url is not a valid URL")?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.has_host(),
                "url must start with https:// or http://"
            );
            ensure!(
                url.username().is_empty() && url.password().is_none(),
                "url must not contain a password; use key_env"
            );
        }
        ensure!(
            self.timeout_seconds
                .is_none_or(|limit| (1..=60).contains(&limit)),
            "timeout_seconds must be from 1 to 60"
        );
        for value in self.headers.values() {
            variables(value)?;
        }
        // Azure rates in steps from 0, which means harmless.
        let (least, most) = match self.kind {
            AzureContentSafety => (1.0, 7.0),
            _ => (0.0, 1.0),
        };
        let scores = self.thresholds.values().chain(&self.minimum_score);
        for score in scores {
            ensure!(
                (least..=most).contains(score),
                "a score is from {least} to {most}"
            );
        }
        Ok(())
    }

    /// Whether it runs without being named.
    pub fn is_for(&self, who: &super::Who) -> bool {
        let is_left_out = |kind: &str, name: &Option<String>| {
            name.as_ref().is_some_and(|name| {
                let mut all = self.except.iter();
                all.any(|one| one.strip_prefix(kind) == Some(name))
            })
        };
        !self.optional && !is_left_out("team:", &who.team) && !is_left_out("user:", &who.user)
    }

    /// Whoever may add guardrails in the dashboard must not be able to read the machine's secrets.
    pub fn check_from_dashboard(&self) -> Result<()> {
        ensure!(
            self.key_env
                .as_ref()
                .is_none_or(|name| name.starts_with(KEY_PREFIX)),
            "put the key in a variable whose name starts with {KEY_PREFIX}, or add the guardrail \
             to the config file"
        );
        // Without a variable of its own, the gateway's key for the service is sent, or Google's
        // token. Those are for the service only.
        let own = match self.kind {
            Kind::Lakera => "api.lakera.ai",
            Kind::AzureContentSafety => "cognitiveservices.azure.com",
            Kind::ModelArmor => "googleapis.com",
            _ => "",
        };
        if let Some(url) = self.url.as_ref().filter(|_| !own.is_empty()) {
            let url = reqwest::Url::parse(url)?;
            let host = url.host_str().unwrap_or_default();
            let is_own = host == own || host.ends_with(&format!(".{own}"));
            ensure!(
                self.key_env.is_some() || url.scheme() == "https" && is_own,
                "name a variable with the key for {host} in key_env, or add the guardrail to the \
                 config file"
            );
        }
        for value in self.headers.values() {
            for name in variables(value)? {
                ensure!(
                    name.starts_with(KEY_PREFIX),
                    "{name} can't be sent from here; use a variable whose name starts with \
                     {KEY_PREFIX}"
                );
            }
        }
        Ok(())
    }
}
