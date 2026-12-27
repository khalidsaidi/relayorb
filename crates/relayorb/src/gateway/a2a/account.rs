//! What has been charged for a task already. A task can take several messages, and each time the
//! agent sends all that it wrote so far.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::wire::plain;
use crate::gateway::config::digest;

/// What an answer has in it, by the name of the artifact or message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Heard {
    texts: BTreeMap<String, String>,
    /// Those of which only what is new was heard.
    more: BTreeSet<String>,
}

impl Heard {
    /// Reads a message or a task. `more` names the artifacts of which only the end is there.
    pub fn of(whole: &Value, more: &BTreeSet<String>) -> Self {
        let mut texts = BTreeMap::new();
        let mut add = |kind: &str, id: &Value, holder: &Value| {
            let text = plain(holder);
            if !text.is_empty() {
                *texts
                    .entry(format!("{kind} {id}"))
                    .or_insert_with(String::new) += &text;
            }
        };
        for message in [&whole["message"], &whole["task"]["status"]["message"]] {
            add("message", &message["messageId"], message);
        }
        for artifact in whole["task"]["artifacts"].as_array().into_iter().flatten() {
            add("artifact", &artifact["artifactId"], artifact);
        }
        let more = more.iter().map(|id| format!("artifact {id}"));
        Self {
            texts,
            more: more.collect(),
        }
    }
}

fn print(text: &str) -> String {
    hex::encode(&digest(text)[..12])
}

/// The state of a task's bill.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    /// How much of each text is charged, and what that part was.
    charged: BTreeMap<String, (usize, String)>,
    /// Requests that may not be settled yet, with the size of their messages.
    pub open: Vec<(String, u64)>,
}

impl Account {
    /// Notes that all of this is charged now, and says how many bytes of it weren't before.
    pub fn charge(&mut self, heard: &Heard) -> usize {
        let mut new = 0;
        for (name, text) in &heard.texts {
            let known = self.charged.get(name);
            if heard.more.contains(name) {
                new += text.len();
                let before = known.map_or(0, |(length, _)| *length);
                // Only its length is known, not all of it.
                self.charged
                    .insert(name.clone(), (before + text.len(), String::new()));
                continue;
            }
            let before = known.map_or(0, |(length, was)| {
                let is_same = |part: &str| was.is_empty() || print(part) == *was;
                match text.get(..*length) {
                    Some(part) if is_same(part) => *length,
                    // Something else took its place.
                    _ => 0,
                }
            });
            new += text.len() - before;
            self.charged.insert(name.clone(), (text.len(), print(text)));
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nothing_is_charged_twice_and_nothing_is_forgotten() {
        let task = |artifacts: Value| json!({"task":{"artifacts":artifacts}});
        let one = |id: &str, text: &str| json!({"artifactId":id,"parts":[{"text":text}]});
        let all = |whole: &Value| Heard::of(whole, &BTreeSet::new());
        let mut account = Account::default();
        assert_eq!(account.charge(&all(&task(json!([one("a", "12345")])))), 5);
        let longer = task(json!([one("a", "1234567"), one("b", "xyz")]));
        assert_eq!(account.charge(&all(&longer)), 5);
        assert_eq!(account.charge(&all(&longer)), 0);
        // An agent may leave out what it sent before.
        assert_eq!(account.charge(&all(&task(json!([one("c", "1")])))), 1);
        // Another text under the same name is new.
        assert_eq!(account.charge(&all(&task(json!([one("a", "ABCDEFG")])))), 7);
        // A stream may only have the end of an artifact.
        let more = BTreeSet::from([json!("a").to_string()]);
        let end = Heard::of(&task(json!([one("a", "HI")])), &more);
        assert_eq!(account.charge(&end), 2);
        assert_eq!(
            account.charge(&all(&task(json!([one("a", "ABCDEFGHI")])))),
            0
        );
        let said = |id: &str| {
            json!({"task":{"status":{"message":{"messageId":id,
            "parts":[{"text":"Which?"}]}}}})
        };
        assert_eq!(account.charge(&all(&said("1"))), 6);
        assert_eq!(account.charge(&all(&said("1"))), 0);
        assert_eq!(account.charge(&all(&said("2"))), 6);
    }
}
