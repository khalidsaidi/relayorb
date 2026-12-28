//! Lakera Guard, Azure AI Content Safety and Google Model Armor.

use std::collections::BTreeSet;

use anyhow::{ensure, Context, Result};
use futures_util::{future::BoxFuture, stream, FutureExt, StreamExt, TryStreamExt};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{parts, Found, Outside, Side, Verdict, MOST_AT_ONCE};
use crate::gateway::guard::settings::{Action, Guardrail, Kind};

/// Azure takes 10,000 characters at a time.
const AZURE_PART: usize = 10_000;
/// Model Armor reads up to 10,000 tokens.
const ARMOR_PART: usize = 20_000;
const LAKERA_PART: usize = 60_000;

/// What Azure calls the kinds of harm that it rates, from 0 to 6.
pub const HARMS: [&str; 4] = ["Hate", "SelfHarm", "Sexual", "Violence"];
/// Azure's own filters block from here, which it calls medium.
const MEDIUM: f64 = 4.0;
/// What `only` can choose for Azure.
pub const AZURE_CHECKS: [&str; 2] = ["harm", "prompt_attacks"];

pub const VERSION: &str = "2024-09-01";

/// Where each service is, without what comes after the resource for Azure.
pub fn address(settings: &Guardrail) -> String {
    let url = settings.url.as_deref().map(|url| url.trim_end_matches('/'));
    match settings.kind {
        Kind::Lakera => match url {
            Some(url) if url.ends_with("/guard") => url.to_owned(),
            Some(url) => format!("{}/v2/guard", url.trim_end_matches("/v2")),
            None => "https://api.lakera.ai/v2/guard".to_owned(),
        },
        Kind::ModelArmor => {
            let region = settings.region.as_deref().unwrap_or_default();
            let base = match url {
                Some(url) => url.to_owned(),
                None => format!("https://modelarmor.{region}.rep.googleapis.com"),
            };
            format!(
                "{base}/v1/projects/{}/locations/{region}/templates/{}",
                settings.project.as_deref().unwrap_or_default(),
                settings.guardrail_id.as_deref().unwrap_or_default()
            )
        }
        _ => format!(
            "{}/contentsafety",
            url.unwrap_or_default().trim_end_matches("/contentsafety")
        ),
    }
}

/// Makes a list of what was wrong into a reason.
fn verdict(who: &str, wrong: BTreeSet<String>) -> Verdict {
    match wrong.is_empty() {
        true => Verdict::Fine,
        false => {
            let wrong: Vec<String> = wrong.into_iter().collect();
            Verdict::Blocked(format!("{who} found {}.", wrong.join(", ")))
        }
    }
}

/// `pii/credit_card` as `credit_card`, `pi_and_jailbreak` as it is.
fn plain(name: &str) -> String {
    let name = name.rsplit('/').next().unwrap_or(name);
    let name = name.to_ascii_lowercase().replace(['-', ' '], "_");
    let letters = name
        .chars()
        .filter(|it| it.is_ascii_alphanumeric() || *it == '_');
    letters.take(60).collect()
}

/// Where a text that Lakera names is. It counts letters and sends the text along, which shows
/// whether both count the same way.
fn locate(part: &str, start: usize, named: &str) -> Vec<(usize, usize)> {
    if named.is_empty() {
        return Vec::new();
    }
    let at = |letter: usize| part.char_indices().nth(letter).map(|(at, _)| at);
    if let Some(start) = at(start).filter(|start| part[*start..].starts_with(named)) {
        return vec![(start, start + named.len())];
    }
    part.match_indices(named)
        .map(|(at, found)| (at, at + found.len()))
        .collect()
}

/// Puts these in order. Where two overlap, the second begins where the first ends.
fn apart(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by_key(|found| (found.start, std::cmp::Reverse(found.end)));
    let mut last = 0;
    found.retain_mut(|found| {
        found.start = found.start.max(last);
        last = last.max(found.end);
        found.start < found.end
    });
    found
}

impl Outside {
    /// Asks about several texts at once, and about long ones in parts. The first that isn't allowed
    /// decides.
    pub(super) async fn hosted(
        &self,
        client: &reqwest::Client,
        side: Side,
        texts: &[&String],
    ) -> Result<Verdict> {
        let answer = side == Side::Answer;
        let most = match self.settings.kind {
            Kind::Lakera => LAKERA_PART,
            Kind::ModelArmor => ARMOR_PART,
            _ => AZURE_PART,
        };
        let (mut places, mut asked) = (Vec::new(), Vec::<BoxFuture<Result<Verdict>>>::new());
        for (place, text) in texts.iter().enumerate() {
            for (offset, part) in parts(text, most) {
                places.push((place, offset, part));
                asked.push(match self.settings.kind {
                    Kind::Lakera => self.lakera(client, side, part).boxed(),
                    Kind::ModelArmor => self.armor(client, side, part).boxed(),
                    _ => self.azure(client, answer, part).boxed(),
                });
            }
        }
        let mut asked = stream::iter(asked).buffered(MOST_AT_ONCE);
        let mut all = vec![String::new(); texts.len()];
        let mut found: Vec<Vec<Found>> = texts.iter().map(|_| Vec::new()).collect();
        let mut is_changed = false;
        let mut places = places.into_iter();
        while let (Some(verdict), Some((place, offset, part))) =
            (asked.try_next().await?, places.next())
        {
            match verdict {
                Verdict::Blocked(why) => return Ok(Verdict::Blocked(why)),
                Verdict::Changed(changed) => {
                    all[place].extend(changed);
                    is_changed = true;
                    continue;
                }
                Verdict::Found(here) => {
                    found[place].extend(here.into_iter().flatten().map(|found| Found {
                        start: offset + found.start,
                        end: offset + found.end,
                        kind: found.kind,
                    }));
                }
                Verdict::Fine => {}
            }
            all[place].push_str(part);
        }
        Ok(if is_changed {
            Verdict::Changed(all)
        } else if found.iter().any(|here| !here.is_empty()) {
            Verdict::Found(found)
        } else {
            Verdict::Fine
        })
    }

    async fn lakera(&self, client: &reqwest::Client, side: Side, part: &str) -> Result<Verdict> {
        #[derive(Deserialize)]
        struct Reply {
            flagged: bool,
            #[serde(default)]
            breakdown: Vec<Detector>,
            #[serde(default)]
            payload: Vec<Place>,
        }
        #[derive(Deserialize)]
        struct Detector {
            #[serde(default)]
            detector_type: String,
            #[serde(default)]
            detected: bool,
        }
        #[derive(Deserialize)]
        struct Place {
            start: usize,
            #[serde(default)]
            text: String,
            #[serde(default)]
            detector_type: String,
        }
        let hides = self.settings.main_action() == Action::Mask;
        let role = if side == Side::Answer {
            "assistant"
        } else {
            "user"
        };
        let mut body = json!({"messages":[{"role":role,"content":part}],"breakdown":true,
            "payload":hides});
        if let Some(project) = &self.settings.project {
            body["project_id"] = json!(project);
        }
        let reply: Reply = self.post(client, &body).await?;
        if !reply.flagged {
            return Ok(Verdict::Fine);
        }
        let (mut wrong, mut found) = (BTreeSet::new(), Vec::new());
        let mut hidden = BTreeSet::new();
        // What can't be hidden is refused, also when only a place is missing.
        for place in reply.payload {
            if !place.detector_type.starts_with("pii") {
                continue;
            }
            let spots = locate(part, place.start, &place.text);
            if spots.is_empty() {
                wrong.insert(plain(&place.detector_type));
            }
            for (start, end) in spots {
                found.push(Found {
                    start,
                    end,
                    kind: plain(&place.detector_type).to_uppercase(),
                });
            }
            hidden.insert(place.detector_type);
        }
        let matters =
            |one: &&Detector| side != Side::Operator || one.detector_type.starts_with("pii");
        let detected = reply.breakdown.iter().filter(|one| one.detected);
        let mut detected = detected.filter(matters).peekable();
        if side != Side::Operator && detected.peek().is_none() {
            wrong.insert("something".to_owned());
        }
        for one in detected {
            if !(hides && hidden.contains(&one.detector_type)) {
                wrong.insert(plain(&one.detector_type));
            }
        }
        if !wrong.is_empty() {
            return Ok(verdict("Lakera", wrong));
        }
        Ok(Verdict::Found(vec![apart(found)]))
    }

    async fn azure(&self, client: &reqwest::Client, answer: bool, part: &str) -> Result<Verdict> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Rated {
            categories_analysis: Vec<Harm>,
            #[serde(default)]
            blocklists_match: Vec<Listed>,
        }
        #[derive(Deserialize)]
        struct Harm {
            category: String,
            #[serde(default)]
            severity: f64,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Listed {
            blocklist_name: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Shielded {
            user_prompt_analysis: Attack,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Attack {
            attack_detected: bool,
        }
        let settings = &self.settings;
        let wants = |check: &str| {
            settings.only.is_empty() || settings.only.iter().any(|only| only == check)
        };
        let mut wrong = BTreeSet::new();
        // An answer can't attack the model.
        let shield = async {
            if answer || !wants(AZURE_CHECKS[1]) {
                return Ok(false);
            }
            let body = json!({"userPrompt":part,"documents":[]});
            let place = format!("{}/text:shieldPrompt?api-version={VERSION}", self.url);
            let reply: Shielded = self.post_to(client, &place, &body).await?;
            anyhow::Ok(reply.user_prompt_analysis.attack_detected)
        };
        let rate = async {
            if !wants(AZURE_CHECKS[0]) {
                return Ok(Vec::new());
            }
            let mut body = Value::Object(settings.settings.clone());
            body["text"] = json!(part);
            let place = format!("{}/text:analyze?api-version={VERSION}", self.url);
            let reply: Rated = self.post_to(client, &place, &body).await?;
            let mut wrong = Vec::new();
            for harm in reply.categories_analysis {
                let limit = match settings.thresholds.is_empty() {
                    true => Some(MEDIUM),
                    false => settings.thresholds.get(&harm.category).copied(),
                };
                if limit.is_some_and(|limit| harm.severity >= limit) {
                    wrong.push(harm.category);
                }
            }
            let lists = reply.blocklists_match.into_iter();
            wrong.extend(lists.map(|list| format!("a word on {}", list.blocklist_name)));
            anyhow::Ok(wrong)
        };
        let (attacks, harms) = futures_util::try_join!(shield, rate)?;
        wrong.extend(harms);
        if attacks {
            wrong.insert("a prompt attack".to_owned());
        }
        Ok(verdict("Azure Content Safety", wrong))
    }

    async fn armor(&self, client: &reqwest::Client, side: Side, part: &str) -> Result<Verdict> {
        let (call, field) = match side == Side::Answer {
            true => ("sanitizeModelResponse", "modelResponseData"),
            false => ("sanitizeUserPrompt", "userPromptData"),
        };
        let mut body = json!({});
        body[field] = json!({"text":part});
        let place = format!("{}:{call}", self.url);
        let reply: Value = self.post_to(client, &place, &body).await?;
        let result = &reply["sanitizationResult"];
        let state = result["filterMatchState"].as_str();
        let state = state.context("its answer isn't what was expected")?;
        let (mut wrong, mut hidden) = (BTreeSet::new(), None);
        if state == "MATCH_FOUND" {
            matches(&result["filterResults"], "", &mut wrong, &mut hidden);
            let hides = self.settings.main_action() == Action::Mask;
            if !hides && hidden.is_some() {
                wrong.insert("sensitive data".to_owned());
            }
            if wrong.is_empty() && hidden.is_none() {
                wrong.insert("something".to_owned());
            }
        }
        if side != Side::Operator && !wrong.is_empty() {
            return Ok(verdict("Model Armor", wrong));
        }
        // A filter that didn't run found nothing either.
        ensure!(
            result["invocationResult"] == "SUCCESS",
            "some of its filters didn't run"
        );
        Ok(match hidden {
            Some(text) => Verdict::Changed(vec![text]),
            None => Verdict::Fine,
        })
    }
}

/// The filters that matched, and the text without sensitive data if a filter took that out.
fn matches(value: &Value, name: &str, wrong: &mut BTreeSet<String>, hidden: &mut Option<String>) {
    match value {
        Value::Array(items) => {
            for item in items {
                matches(item, name, wrong, hidden);
            }
        }
        Value::Object(fields) => {
            let mut inside = BTreeSet::new();
            for (field, value) in fields {
                if field == "deidentifyResult" && value["matchState"] == "MATCH_FOUND" {
                    if let Some(text) = value["data"]["text"].as_str() {
                        *hidden = Some(text.to_owned());
                        continue;
                    }
                }
                // Between the filters and what they found are only wrappers.
                let is_wrapper = field.ends_with("Result") || field.ends_with("Results");
                let name = if is_wrapper { name } else { field };
                matches(value, name, &mut inside, hidden);
            }
            if inside.is_empty() && fields.get("matchState") == Some(&json!("MATCH_FOUND")) {
                inside.insert(plain(name));
            }
            wrong.extend(inside);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_found_however_they_were_counted() {
        let text = "é mail a@b.c or a@b.c";
        assert_eq!(locate(text, 7, "a@b.c"), [(8, 13)]);
        // Something else is there, so every one of them counts.
        assert_eq!(locate(text, 0, "a@b.c"), [(8, 13), (17, 22)]);
        assert!(locate(text, 0, "").is_empty());
    }

    #[test]
    fn overlapping_data_is_hidden_completely() {
        let found = |start, end| Found {
            start,
            end,
            kind: "NAME".to_owned(),
        };
        let all = apart(vec![found(20, 30), found(5, 25), found(0, 10), found(1, 3)]);
        let all: Vec<_> = all.iter().map(|one| (one.start, one.end)).collect();
        assert_eq!(all, [(0, 10), (10, 25), (25, 30)]);
    }

    #[test]
    fn what_model_armor_found_has_a_name() {
        let read = |results: Value| {
            let (mut wrong, mut hidden) = (BTreeSet::new(), None);
            matches(&results, "", &mut wrong, &mut hidden);
            (wrong.into_iter().collect::<Vec<_>>().join(","), hidden)
        };
        let no = "NO_MATCH_FOUND";
        let yes = "MATCH_FOUND";
        let rai = json!({"rai":{"raiFilterResult":{"matchState":yes,"raiFilterTypeResults":{
            "harassment":{"matchState":yes},"dangerous":{"matchState":no}}}},
            "pi_and_jailbreak":{"piAndJailbreakFilterResult":{"matchState":yes}}});
        assert_eq!(read(rai), ("harassment,pi_and_jailbreak".to_owned(), None));
        let list = json!([{"sdpFilterResult":{"deidentifyResult":{"matchState":yes,
            "data":{"text":"I am [PERSON]"}}}},{"csamFilterFilterResult":{"matchState":no}}]);
        assert_eq!(
            read(list),
            (String::new(), Some("I am [PERSON]".to_owned()))
        );
    }
}
