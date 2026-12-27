//! Finds tools by words, so that a model doesn't have to read hundreds of them.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::Value;

/// The words of a text, in small letters. `getOpenIssues` has three.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut last_small = false;
    for letter in text.chars() {
        let begins = letter.is_uppercase() && last_small;
        if !letter.is_alphanumeric() || begins {
            words.push(std::mem::take(&mut word));
        }
        if letter.is_alphanumeric() {
            word.extend(letter.to_lowercase());
        }
        last_small = letter.is_lowercase() || letter.is_numeric();
    }
    words.push(word);
    words.retain(|word| !word.is_empty());
    for word in &mut words {
        // Issues and issue are the same, but class isn't clas.
        if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") {
            word.pop();
        }
    }
    words
}

/// Words that say nothing about a tool.
const EMPTY: [&str; 22] = [
    "a", "an", "and", "are", "by", "can", "for", "from", "in", "into", "is", "it", "me", "my",
    "of", "on", "or", "that", "the", "to", "tool", "with",
];

/// How much each word of a tool counts.
fn weighed(tool: &Value) -> BTreeMap<String, f64> {
    let mut all = BTreeMap::new();
    let mut add = |text: &str, weight: f64| {
        for word in words(text) {
            let sum: &mut f64 = all.entry(word).or_default();
            // Saying it more often helps less each time.
            *sum += weight / (1.0 + *sum);
        }
    };
    let text = |name: &str| tool[name].as_str().unwrap_or_default();
    add(text("name"), 3.0);
    add(text("title"), 2.0);
    add(text("description"), 1.0);
    for (name, field) in tool["inputSchema"]["properties"]
        .as_object()
        .into_iter()
        .flatten()
    {
        add(name, 0.5);
        add(field["description"].as_str().unwrap_or_default(), 0.2);
    }
    all
}

/// The tools that fit a question best, the best first.
pub fn search<'a>(tools: &'a [Value], question: &str, most: usize) -> Vec<&'a Value> {
    let asked: BTreeSet<String> = words(question)
        .into_iter()
        .filter(|word| !EMPTY.contains(&word.as_str()))
        .collect();
    let weighed: Vec<BTreeMap<String, f64>> = tools.iter().map(weighed).collect();
    let mut scores = vec![0.0; tools.len()];
    for word in &asked {
        let fits: Vec<f64> = weighed
            .iter()
            .map(|tool| match tool.get(word) {
                Some(weight) => *weight,
                // repo finds repository, too.
                None if word.len() >= 4 => tool
                    .iter()
                    .filter(|(other, _)| {
                        other.len() >= 4 && (other.starts_with(word) || word.starts_with(*other))
                    })
                    .map(|(_, weight)| weight / 2.0)
                    .fold(0.0, f64::max),
                None => 0.0,
            })
            .collect();
        let having = fits.iter().filter(|fit| **fit > 0.0).count();
        // A word that few tools have says more.
        let rare = (1.0 + tools.len() as f64 / (1.0 + having as f64)).ln();
        for (score, fit) in scores.iter_mut().zip(fits) {
            *score += rare * fit;
        }
    }
    let mut found: Vec<(f64, &Value)> = scores.into_iter().zip(tools).collect();
    found.retain(|(score, _)| *score > 0.0);
    found.sort_by(|one, other| other.0.total_cmp(&one.0));
    found.into_iter().take(most).map(|(_, tool)| tool).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_best_tools_come_first() {
        let tools: Vec<Value> = [
            ("github-create_issue", "Opens a new issue in a repository"),
            ("github-list_issues", "Lists issues in a repository"),
            ("github-searchCode", "Searches code"),
            ("slack-post_message", "Sends a message to a channel"),
            ("mail-send", "Sends an e-mail to someone"),
        ]
        .map(|(name, about)| json!({"name":name,"description":about}))
        .to_vec();
        for (question, expected) in [
            ("create an issue", "github-create_issue"),
            ("find code in the repo", "github-searchCode"),
            ("post a message on Slack", "slack-post_message"),
            ("send mail", "mail-send"),
            ("list the issues", "github-list_issues"),
        ] {
            let found = search(&tools, question, 3);
            assert_eq!(found[0]["name"], expected, "{question}: {found:?}");
        }
        assert!(search(&tools, "weather", 3).is_empty());
        assert!(search(&tools, "of the", 3).is_empty());
        assert_eq!(search(&tools, "issue message", 1).len(), 1);
    }
}
