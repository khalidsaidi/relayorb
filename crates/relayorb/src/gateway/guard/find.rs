//! Finds patterns in a text, and says how much of a text that is still arriving can be let through.

use anyhow::{Context, Result};
use regex_automata::{
    hybrid::dfa,
    meta,
    nfa::thompson,
    util::{pool::Pool, syntax},
    Anchored, Input, MatchKind,
};

use super::patterns::Pattern;

/// A part of a stream is never held longer than this, in bytes.
const MAX_HELD: usize = 8 * 1024;
/// How much of what came before a match can explain it.
pub const CONTEXT: usize = 64;
/// How long a text is held when the automaton can't follow it, in bytes.
const UNSURE: usize = 256;

pub struct Entry<T> {
    pub regex: String,
    /// Whether it must stand apart from letters and digits around it.
    pub apart: bool,
    pub known: Option<&'static Pattern>,
    /// What the match means to whoever looks for it.
    pub meaning: T,
}

impl<T> Entry<T> {
    pub fn known(pattern: &'static Pattern, meaning: T) -> Self {
        Self {
            regex: pattern.regex.replace(r"\d", "[0-9]"),
            apart: pattern.apart,
            known: Some(pattern),
            meaning,
        }
    }

    /// A word or phrase, in upper or lower case.
    pub fn word(word: &str, meaning: T) -> Self {
        let mut regex = String::from("(?i:");
        for (index, part) in word.split_whitespace().enumerate() {
            if index > 0 {
                // Names of files and variables write the same words as project-heron, project_heron
                // or ProjectHeron.
                regex += r"[\s_-]{0,8}";
            }
            for letter in part.chars() {
                if r"\.+*?()|[]{}^$#&-~".contains(letter) {
                    regex.push('\\');
                }
                regex.push(letter);
            }
        }
        let ends_plainly = word.chars().next_back().is_some_and(char::is_alphabetic);
        if ends_plainly && word.chars().count() > 3 {
            regex += "(?:['’]?s)?";
        }
        regex.push(')');
        let edge = |letter: Option<char>| letter.is_some_and(char::is_alphanumeric);
        Self {
            regex,
            apart: edge(word.chars().next()) && edge(word.chars().last()),
            known: None,
            meaning,
        }
    }

    pub fn regex(regex: &str, meaning: T) -> Self {
        Self {
            regex: regex.to_owned(),
            apart: false,
            known: None,
            meaning,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hit {
    pub start: usize,
    pub end: usize,
    pub entry: usize,
}

type Caches = Pool<dfa::Cache, Box<dyn Fn() -> dfa::Cache + Send + Sync>>;

/// Looks for many patterns at once.
pub struct Finder<T> {
    pub entries: Vec<Entry<T>>,
    search: meta::Regex,
    each: Vec<meta::Regex>,
    /// Knows whether a text that starts like a match could still become one.
    follow: std::sync::Arc<dfa::DFA>,
    caches: Caches,
}

impl<T> Finder<T> {
    pub fn new(entries: Vec<Entry<T>>) -> Result<Self> {
        let trees = entries
            .iter()
            .map(|entry| {
                syntax::parse(&entry.regex)
                    .with_context(|| format!("{} is not a valid regular expression", entry.regex))
            })
            .collect::<Result<Vec<_>>>()?;
        let search = meta::Regex::builder()
            .build_many_from_hir(&trees)
            .context("the patterns are too large")?;
        let each = trees
            .iter()
            .map(|tree| Ok(meta::Regex::builder().build_from_hir(tree)?))
            .collect::<Result<Vec<_>>>()?;
        let nfa = thompson::Compiler::new()
            .build_many_from_hir(&trees)
            .context("the patterns are too large")?;
        let follow = dfa::DFA::builder()
            .configure(
                dfa::Config::new()
                    .match_kind(MatchKind::All)
                    .unicode_word_boundary(true)
                    .cache_capacity(8 * 1024 * 1024)
                    .skip_cache_capacity_check(true),
            )
            .build_from_nfa(nfa)
            .context("the patterns are too large")?;
        let follow = std::sync::Arc::new(follow);
        let own = follow.clone();
        Ok(Self {
            entries,
            search,
            each,
            follow,
            caches: Pool::new(Box::new(move || own.create_cache())),
        })
    }

    /// All matches from `from` on, from left to right and without overlaps.
    pub fn find(&self, text: &str, from: usize) -> Vec<Hit> {
        let mut hits = Vec::new();
        if self.entries.is_empty() {
            return hits;
        }
        let mut at = from;
        while at < text.len() {
            let Some(found) = self.search.find(Input::new(text).range(at..)) else {
                break;
            };
            let first = found.pattern().as_usize();
            let start = found.start();
            let hit = self.accept(text, first, start, found.end()).or_else(|| {
                (0..self.each.len())
                    .filter(|entry| *entry != first)
                    .find_map(|entry| {
                        let input = Input::new(text).range(start..).anchored(Anchored::Yes);
                        let found = self.each[entry].find(input)?;
                        self.accept(text, entry, start, found.end())
                    })
            });
            at = match hit {
                Some(hit) => {
                    hits.push(hit);
                    hit.end.max(next(text, start))
                }
                None => next(text, start),
            };
        }
        hits
    }

    /// Checks what an expression can't, and leaves out what it took too much.
    fn accept(&self, text: &str, index: usize, start: usize, end: usize) -> Option<Hit> {
        let entry = &self.entries[index];
        if start == end {
            return None;
        }
        if entry.apart && text[..start].chars().next_back().is_some_and(joins) {
            return None;
        }
        let Some(known) = entry.known else {
            let apart = !entry.apart || !text[end..].chars().next().is_some_and(joins);
            return apart.then_some(Hit {
                start,
                end,
                entry: index,
            });
        };
        if !known.near.is_empty() && !explained(&text[..start], known.near) {
            return None;
        }
        // A card number may be followed by its date, and both look like one long number.
        let mut end = end;
        for _ in 0..6 {
            let apart = !entry.apart || !text[end..].chars().next().is_some_and(joins);
            if apart && (known.check)(&text[start..end]) {
                let start = start + (known.value)(&text[start..end]);
                let tail = text[start..end].trim_end_matches('@').len();
                let end = if known.kind == "password" {
                    start + tail
                } else {
                    end
                };
                return (start < end).then_some(Hit {
                    start,
                    end,
                    entry: index,
                });
            }
            let shorter = text[start..end].rfind([' ', '-', '.', '/'])?;
            let input = Input::new(text)
                .range(start..start + shorter)
                .anchored(Anchored::Yes);
            end = self.each[index].find(input)?.end();
        }
        None
    }

    /// Whether the text from `start` could still be the beginning of a match.
    fn is_open(&self, cache: &mut dfa::Cache, text: &str, start: usize) -> bool {
        let unsure = text.len() - start < UNSURE;
        let input = Input::new(text).range(start..).anchored(Anchored::Yes);
        let Ok(mut state) = self.follow.start_state_forward(cache, &input) else {
            return unsure;
        };
        for byte in &text.as_bytes()[start..] {
            state = match self.follow.next_state(cache, state, *byte) {
                Ok(state) => state,
                Err(_) => return unsure,
            };
            if state.is_dead() {
                return false;
            }
            if state.is_quit() {
                return unsure;
            }
        }
        true
    }

    /// The matches in a text that is still arriving, and where the part begins that has to wait
    /// for more.
    pub fn settle(&self, text: &str, from: usize) -> (Vec<Hit>, usize) {
        let mut hits = self.find(text, from);
        let mut cache = self.caches.get();
        let mut at = from;
        let mut cut = None;
        for (index, stop) in hits
            .iter()
            .map(|hit| (hit.start, hit.end))
            .chain([(text.len(), text.len())])
            .enumerate()
        {
            while at <= stop.0 && at < text.len() {
                if self.is_open(&mut cache, text, at) {
                    cut = Some((index, at));
                    break;
                }
                at = next(text, at);
            }
            if cut.is_some() {
                break;
            }
            at = stop.1;
        }
        match cut {
            Some((count, cut)) if text.len() - cut <= MAX_HELD => {
                hits.truncate(count);
                // A match can start before the part that it hides.
                let cut = hits.last().map_or(cut, |hit| cut.max(hit.end));
                (hits, cut)
            }
            _ => (hits, text.len()),
        }
    }
}

fn joins(letter: char) -> bool {
    letter.is_alphanumeric() || letter == '_'
}

fn next(text: &str, at: usize) -> usize {
    at + text[at..].chars().next().map_or(1, char::len_utf8)
}

/// Whether one of the words comes shortly before.
fn explained(before: &str, words: &[&str]) -> bool {
    let mut start = before.len().saturating_sub(CONTEXT);
    while !before.is_char_boundary(start) {
        start += 1;
    }
    let before = before[start..].to_lowercase();
    words.iter().any(|word| {
        before.match_indices(word).any(|(at, _)| {
            let starts = !before[..at]
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric);
            // A short word could be the start of any other.
            let ends = word.len() > 3
                || !before[at + word.len()..]
                    .chars()
                    .next()
                    .is_some_and(char::is_alphabetic);
            starts && ends
        })
    })
}

#[cfg(test)]
mod tests {
    use super::{
        super::patterns::{PERSONAL, SECRETS},
        *,
    };

    fn all() -> Finder<&'static str> {
        let known = SECRETS.iter().chain(PERSONAL);
        let entries = known
            .map(|pattern| Entry::known(pattern, pattern.tag))
            .collect();
        Finder::new(entries).unwrap()
    }

    fn found<'a>(finder: &Finder<&'static str>, text: &'a str) -> Vec<(&'static str, &'a str)> {
        let hits = finder.find(text, 0);
        hits.iter()
            .map(|hit| (finder.entries[hit.entry].meaning, &text[hit.start..hit.end]))
            .collect()
    }

    #[test]
    fn words_can_have_any_sign() {
        for word in [r"a<b>\c/d", "50% (off)", "#x@y!", "~`'\"-&"] {
            let finder = Finder::new(vec![Entry::word(word, ())]).unwrap();
            let hits = finder.find(&format!("so {word} is"), 0);
            assert_eq!(hits.len(), 1, "{word}");
            assert_eq!((hits[0].start, hits[0].end), (3, 3 + word.len()));
        }
    }

    #[test]
    fn personal_data_and_secrets_are_found() {
        let finder = all();
        for (text, expected) in [
            (
                "write to ana.b+x@mail.example.co.uk.",
                vec![("EMAIL", "ana.b+x@mail.example.co.uk")],
            ),
            (
                "card 4111 1111 1111 1111 12/27 cvv 123",
                vec![("CARD", "4111 1111 1111 1111")],
            ),
            ("order 4111 1111 1111 1112 shipped", vec![]),
            (
                "SSN 536-90-4399, call (212) 555-0142",
                vec![("SSN", "536-90-4399"), ("PHONE", "(212) 555-0142")],
            ),
            (
                "my social security number is 536904399",
                vec![("SSN", "536904399")],
            ),
            (
                "ring me on +44 20 7946 0958 please",
                vec![("PHONE", "+44 20 7946 0958")],
            ),
            (
                "born on March 3, 1988 in Oslo",
                vec![("BIRTHDATE", "March 3, 1988")],
            ),
            ("released on March 3, 1988 in Oslo", vec![]),
            ("version 1.2.3, 10000000 rows in 2024-01-02", vec![]),
            (
                "lives at 12 North Oak Street, Apt 4",
                vec![("ADDRESS", "12 North Oak Street, Apt 4")],
            ),
            (
                "postgres://bob:s3cr3t!x@db:5432/a",
                vec![("PASSWORD", "s3cr3t!x")],
            ),
            (
                "DB_PASSWORD=\"hunter2-Blue\"",
                vec![("PASSWORD", "hunter2-Blue")],
            ),
            ("password = os.environ['X']", vec![]),
            ("let token = parser.next_token();", vec![]),
            (
                "key AKIAIOSFODNN7EXAMPLE ok",
                vec![("AWS_KEY", "AKIAIOSFODNN7EXAMPLE")],
            ),
            (
                "my credit card is 4532 0158 7452 6987",
                vec![("CARD", "4532 0158 7452 6987")],
            ),
            (
                "SSN 680 445 376, or 583-54-4036",
                vec![("SSN", "680 445 376"), ("SSN", "583-54-4036")],
            ),
            (
                "Address: 46162 Matthew Row, Lagos",
                vec![("ADDRESS", "46162 Matthew Row")],
            ),
            ("IP address on 12 March At Noon", vec![]),
            ("the 12 Angry Men", vec![]),
            ("Phone: 01614960073", vec![("PHONE", "01614960073")]),
            (
                "log in with the password G8$hP9mLz! today",
                vec![("PASSWORD", "G8$hP9mLz!")],
            ),
            (
                "a password needs 8-16 letters, as in RFC2617-Digest",
                vec![],
            ),
            (
                "The API key 7a2f1d32-4b8c-4f4e-8f9a-1b2c3d4e5f6a works",
                vec![("KEY", "7a2f1d32-4b8c-4f4e-8f9a-1b2c3d4e5f6a")],
            ),
            ("an API key for claude-sonnet-4-5-20250929", vec![]),
            ("token_url: https://a.example.com/Oauth2/v2.0", vec![]),
        ] {
            assert_eq!(found(&finder, text), expected, "{text}");
        }
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nabc/+=\n-----END RSA PRIVATE KEY-----";
        let text = format!("a {pem} and more words");
        let hits = found(&finder, &text);
        assert_eq!(hits, [("PRIVATE_KEY", pem)]);
        assert_eq!(
            found(&finder, r#"{"password": "tr0ub4dor&3;x", "n": 1}"#),
            [("PASSWORD", "tr0ub4dor&3;x")]
        );
    }

    #[test]
    fn a_stream_gives_the_same_matches_however_it_is_cut() {
        let finder = all();
        let text = "Mail ana@example.com or call +1 212 555 0142. Card 4111 1111 1111 1111 12/27, \
                    key sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123 then åäö. password: Hunter2-Blue \
                    and the rest flows.";
        let whole = found(&finder, text);
        assert_eq!(whole.len(), 5, "{whole:?}");
        for size in [1, 2, 3, 5, 7, 11, 40] {
            let (mut sent, mut had, mut longest) = (0, Vec::new(), 0);
            let letters: Vec<usize> = text.char_indices().map(|(at, _)| at).skip(1).collect();
            for end in letters.iter().copied().step_by(size) {
                let (hits, cut) = finder.settle(&text[..end], sent);
                had.extend(
                    hits.iter()
                        .map(|hit| (finder.entries[hit.entry].meaning, &text[hit.start..hit.end])),
                );
                sent = cut;
                longest = longest.max(end - cut);
            }
            had.extend(
                finder
                    .find(text, sent)
                    .iter()
                    .map(|hit| (finder.entries[hit.entry].meaning, &text[hit.start..hit.end])),
            );
            assert_eq!(had, whole, "in pieces of {size}");
            assert!(longest < 60, "held {longest} bytes");
        }
    }

    #[test]
    fn plain_text_is_only_one_word_behind() {
        let finder = all();
        let text = "The quick brown fox jumps over the lazy dog and ";
        assert_eq!(finder.settle(text, 0), (vec![], text.len()));
        assert_eq!(finder.settle("The quick brown fo", 0).1, 16);
    }

    #[test]
    fn words_match_in_any_case_and_stand_alone() {
        let finder =
            Finder::new(vec![Entry::word("blue bird", ()), Entry::word("C++", ())]).unwrap();
        assert_eq!(finder.find("a Blue  BIRD, bluebirdy, c++", 0).len(), 2);
        for same in ["BLUE-BIRD", "BlueBird", "blue_birds", "blue bird's"] {
            assert_eq!(finder.find(same, 0).len(), 1, "{same}");
        }
    }
}
