//! The parts of SCIM that are only about JSON: filters, changes, and which fields count.

use serde_json::{json, Map, Value};

pub const USER_FIELDS: &[&str] = &[
    "userName",
    "externalId",
    "displayName",
    "name",
    "emails",
    "active",
];
pub const GROUP_FIELDS: &[&str] = &["displayName", "externalId"];

/// Some directories send texts where the standard has true and false.
pub fn is_true(value: &Value) -> bool {
    match value {
        Value::Bool(value) => *value,
        Value::String(value) => value.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

/// A field by its name, in which upper and lower case don't matter.
pub fn field<'a>(object: &'a Value, name: &str) -> Option<&'a Value> {
    let fields = object.as_object()?;
    fields.get(name).or_else(|| {
        let mut all = fields.iter();
        all.find(|(field, _)| field.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    })
}

/// Keeps what RelayOrb uses. The rest, such as phone numbers and passwords, is nothing it needs.
fn keep(sent: &Value, fields: &[&str]) -> Result<Value, String> {
    let mut kept = json!({});
    for name in fields {
        let Some(value) = field(sent, name).filter(|value| !value.is_null()) else {
            continue;
        };
        let value = match *name {
            "active" => match value {
                Value::Bool(_) => value.clone(),
                Value::String(text) if text.eq_ignore_ascii_case("true") => json!(true),
                Value::String(text) if text.eq_ignore_ascii_case("false") => json!(false),
                _ => return Err("active has to be true or false".to_owned()),
            },
            "name" if value.is_object() => value.clone(),
            "emails" => emails(value)?,
            _ if value.is_string() => value.clone(),
            _ => return Err(format!("{name} has the wrong type")),
        };
        kept[*name] = value;
    }
    Ok(kept)
}

fn emails(value: &Value) -> Result<Value, String> {
    let wrong = || "emails has to be a list of objects with a value".to_owned();
    let mut kept = Vec::new();
    for email in value.as_array().ok_or_else(wrong)? {
        let Some(address) = field(email, "value").and_then(Value::as_str) else {
            return Err(wrong());
        };
        let mut one = json!({"value":address});
        if let Some(kind) = field(email, "type").filter(|kind| kind.is_string()) {
            one["type"] = kind.clone();
        }
        if let Some(primary) = field(email, "primary") {
            one["primary"] = json!(is_true(primary));
        }
        kept.push(one);
    }
    Ok(json!(kept))
}

pub fn user(sent: &Value) -> Result<Value, String> {
    keep(sent, USER_FIELDS)
}

pub fn group(sent: &Value) -> Result<Value, String> {
    keep(sent, GROUP_FIELDS)
}

/// The IDs in a list of members.
pub fn ids(members: &Value) -> Result<Vec<String>, String> {
    let one = |member: &Value| match member {
        Value::String(id) => Some(id.clone()),
        member => Some(field(member, "value")?.as_str()?.to_owned()),
    };
    let ids: Option<Vec<String>> = match members {
        Value::Null => Some(Vec::new()),
        Value::Array(all) => all.iter().map(one).collect(),
        member => one(member).map(|id| vec![id]),
    };
    let mut ids = ids.ok_or("each member needs a value with the ID of a user")?;
    ids.sort();
    ids.dedup();
    Ok(ids)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Add,
    Replace,
    Remove,
}

#[derive(Clone, Debug)]
pub struct Edit {
    pub kind: Kind,
    pub path: Option<Place>,
    /// None if it wasn't sent, which means everything when something is removed.
    pub value: Option<Value>,
}

/// Reads the body of a PATCH. A change without a path becomes one for each field.
pub fn operations(body: &Value) -> Result<Vec<Edit>, String> {
    let list = field(body, "Operations").and_then(Value::as_array);
    let mut edits = Vec::new();
    for operation in list.ok_or("Operations has to be a list")? {
        let kind = field(operation, "op").and_then(Value::as_str);
        let kind = match kind.unwrap_or_default().to_ascii_lowercase().as_str() {
            "add" => Kind::Add,
            "replace" => Kind::Replace,
            "remove" => Kind::Remove,
            other => return Err(format!("\"{other}\" is no operation")),
        };
        let value = field(operation, "value").cloned();
        let path = field(operation, "path").and_then(Value::as_str);
        match (path.filter(|path| !path.is_empty()), value) {
            (Some(path), value) => edits.push(Edit {
                kind,
                path: Some(Place::parse(path)?),
                value,
            }),
            (None, Some(Value::Object(fields))) if kind != Kind::Remove => {
                for (path, value) in fields {
                    edits.push(Edit {
                        kind,
                        // A whole extension holds nothing that RelayOrb uses.
                        path: Place::parse(&path).ok(),
                        value: Some(value),
                    });
                }
            }
            _ => return Err("This operation needs a path".to_owned()),
        }
    }
    Ok(edits)
}

/// Where in a resource something is, such as `emails[type eq "work"].value`.
#[derive(Clone, Debug)]
pub struct Place {
    field: String,
    only: Option<Filter>,
    part: Option<String>,
}

impl Place {
    fn parse(path: &str) -> Result<Self, String> {
        let wrong = || format!("{path} is no path");
        let path = path.trim();
        // The colon in a value isn't one of a schema's name.
        let head = path.split('[').next().unwrap_or_default();
        let (start, core) = match head.rfind(':') {
            Some(at) => (at + 1, head[..at].to_ascii_lowercase()),
            None => (0, String::new()),
        };
        // `…:2.0:User:name` has the version in front of the last part but one.
        let is_foreign = !core.is_empty() && !core.contains(":schemas:core:2.0:");
        let rest = &path[start..];
        let (field, only, part) = match rest.split_once('[') {
            Some((field, rest)) => {
                let (filter, rest) = rest.rsplit_once(']').ok_or_else(wrong)?;
                (field, Some(Filter::parse(filter)?), rest.strip_prefix('.'))
            }
            None => match rest.split_once('.') {
                Some((field, part)) => (field, None, Some(part)),
                None => (rest, None, None),
            },
        };
        let is_name = |name: &str| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|it| it.is_ascii_alphanumeric() || b"_$-".contains(&it))
        };
        if !is_name(field) || !part.is_none_or(is_name) {
            return Err(wrong());
        }
        Ok(Self {
            field: if is_foreign {
                format!("{core}:{field}")
            } else {
                field.to_owned()
            },
            only,
            part: part.map(str::to_owned),
        })
    }

    fn is(&self, name: &str) -> bool {
        self.field.eq_ignore_ascii_case(name)
    }

    /// What is there. Values in lists count one by one.
    fn values<'a>(&self, resource: &'a Value) -> Vec<&'a Value> {
        let Some(value) = field(resource, &self.field) else {
            return Vec::new();
        };
        let items: Vec<&Value> = match value {
            Value::Array(all) => all.iter().collect(),
            one => vec![one],
        };
        let items = items
            .into_iter()
            .filter(|item| self.only.as_ref().is_none_or(|only| only.matches(item)));
        let items = items.filter_map(|item| match (&self.part, item) {
            (Some(part), item) => field(item, part),
            // A comparison with a whole item is about its value.
            (None, Value::Object(_)) if value.is_array() => field(item, "value"),
            (None, item) => Some(item),
        });
        items.filter(|value| !value.is_null()).collect()
    }
}

/// Which members a change adds and removes.
#[derive(Default)]
pub struct Part {
    /// Everyone else leaves.
    pub only: bool,
    pub add: Vec<String>,
    pub remove: Vec<String>,
}

/// The change of members that an edit asks for, if it is about them.
pub fn members(edit: &Edit) -> Result<Option<Part>, String> {
    let Some(path) = edit.path.as_ref().filter(|path| path.is("members")) else {
        return Ok(None);
    };
    let mut part = Part::default();
    let named = match &path.only {
        None => None,
        Some(only) => match only.exact() {
            Some(("value", id)) => Some(id.to_owned()),
            _ => return Err("Members can be chosen by their value only".to_owned()),
        },
    };
    match (edit.kind, named, &edit.value) {
        (Kind::Remove, Some(id), _) => part.remove.push(id),
        // Without a list, everyone leaves. An empty list means no one.
        (Kind::Remove, None, None) => part.only = true,
        (Kind::Remove, None, Some(list)) => part.remove = ids(list)?,
        (_, Some(_), _) => return Err("A member can't be changed, only added or removed".into()),
        (kind, None, Some(list)) => {
            part.only = kind == Kind::Replace;
            part.add = ids(list)?;
        }
        (_, None, None) => return Err("This operation needs a value".to_owned()),
    }
    Ok(Some(part))
}

/// Changes a resource. Fields that RelayOrb doesn't keep are left out later.
pub fn patch(resource: &mut Value, edit: &Edit) -> Result<(), String> {
    let Some(path) = &edit.path else {
        return Ok(());
    };
    let mut known = USER_FIELDS.iter();
    let Some(name) = known.find(|name| path.is(name)) else {
        return Ok(());
    };
    let resource = resource.as_object_mut().ok_or("This isn't an object")?;
    let value = match (edit.kind, &edit.value) {
        (Kind::Remove, _) => Value::Null,
        (_, Some(value)) => value.clone(),
        (_, None) => return Err("This operation needs a value".to_owned()),
    };
    if *name == "emails" {
        return patch_emails(resource, path, edit.kind, value);
    }
    let Some(part) = &path.part else {
        let both = (resource.get_mut(*name), value);
        if let (Some(Value::Object(there)), Value::Object(more)) = both {
            there.extend(more);
        } else if edit.kind == Kind::Remove {
            resource.shift_remove(*name);
        } else {
            resource.insert((*name).to_owned(), edit.value.clone().unwrap_or_default());
        }
        return Ok(());
    };
    let whole = resource.entry(*name).or_insert_with(|| json!({}));
    let whole = whole
        .as_object_mut()
        .ok_or_else(|| format!("{name} has no parts"))?;
    set(whole, part, value);
    Ok(())
}

fn set(object: &mut Map<String, Value>, name: &str, value: Value) {
    let there = object.keys().find(|key| key.eq_ignore_ascii_case(name));
    let name = there.cloned().unwrap_or_else(|| name.to_owned());
    if value.is_null() {
        object.shift_remove(&name);
    } else {
        object.insert(name, value);
    }
}

fn patch_emails(
    resource: &mut Map<String, Value>,
    path: &Place,
    kind: Kind,
    value: Value,
) -> Result<(), String> {
    let list = resource.entry("emails").or_insert_with(|| json!([]));
    let list = list.as_array_mut().ok_or("emails isn't a list")?;
    let chosen = |item: &Value| path.only.as_ref().is_none_or(|only| only.matches(item));
    match (&path.part, kind) {
        (None, Kind::Remove) => list.retain(|item| !chosen(item)),
        (None, _) => {
            if kind == Kind::Replace {
                list.retain(|item| !chosen(item));
            }
            let new = match value {
                Value::Array(all) => all,
                one => vec![one],
            };
            for item in new {
                if is_true(&item["primary"]) {
                    for other in list.iter_mut().filter_map(Value::as_object_mut) {
                        other.shift_remove("primary");
                    }
                }
                list.retain(|there| there["value"] != item["value"]);
                list.push(item);
            }
        }
        (Some(part), _) => {
            if part.eq_ignore_ascii_case("primary") && is_true(&value) {
                // Only one can be the main one.
                for item in list.iter_mut().filter_map(Value::as_object_mut) {
                    item.shift_remove("primary");
                }
            }
            if kind != Kind::Remove && !list.iter().any(chosen) {
                // It says what the new one is like, such as `type eq "work"`.
                let mut new = json!({});
                if let Some((name, kind)) = path.only.as_ref().and_then(Filter::exact) {
                    new[name] = json!(kind);
                }
                list.push(new);
                if let Some(new) = list.last_mut().and_then(Value::as_object_mut) {
                    set(new, part, value);
                }
                return Ok(());
            }
            for item in list.iter_mut() {
                if chosen(item) {
                    if let Some(item) = item.as_object_mut() {
                        set(item, part, value.clone());
                    }
                }
            }
            // Without an address there is nothing left of it.
            list.retain(|item| item["value"].is_string());
        }
    }
    Ok(())
}

/// A search, as `or` of `and` of comparisons.
#[derive(Clone, Debug)]
pub struct Filter(Vec<Vec<Test>>);

#[derive(Clone, Debug)]
struct Test {
    place: Place,
    compare: Compare,
    value: Value,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Compare {
    Equal,
    NotEqual,
    Contains,
    Starts,
    Ends,
    Present,
}

/// Splits at spaces outside of quotes and brackets.
fn words(text: &str) -> Result<Vec<String>, String> {
    let (mut words, mut word) = (Vec::new(), String::new());
    let (mut quoted, mut escaped, mut depth) = (false, false, 0_u32);
    for letter in text.chars() {
        if quoted {
            quoted = escaped || letter != '"';
            escaped = !escaped && letter == '\\';
        } else {
            match letter {
                '"' => quoted = true,
                '[' => depth += 1,
                ']' => depth = depth.saturating_sub(1),
                ' ' if depth == 0 => {
                    if !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                    }
                    continue;
                }
                _ => {}
            }
        }
        word.push(letter);
    }
    if quoted || depth > 0 {
        return Err(format!("{text} isn't complete"));
    }
    if !word.is_empty() {
        words.push(word);
    }
    Ok(words)
}

impl Filter {
    pub fn parse(text: &str) -> Result<Self, String> {
        // Filters in brackets can hold others.
        if text.len() > 4_000 || text.matches('[').count() > 4 {
            return Err("This filter is too long".to_owned());
        }
        let wrong = || {
            format!(
                "RelayOrb doesn't understand {text}. It knows eq, ne, co, sw, ew and pr, with and \
                 and or"
            )
        };
        let mut words = words(text)?.into_iter();
        let mut any = vec![Vec::new()];
        loop {
            let place = Place::parse(&words.next().ok_or_else(wrong)?).map_err(|_| wrong())?;
            let compare = words.next().ok_or_else(wrong)?;
            let compare = match compare.to_ascii_lowercase().as_str() {
                "eq" => Compare::Equal,
                "ne" => Compare::NotEqual,
                "co" => Compare::Contains,
                "sw" => Compare::Starts,
                "ew" => Compare::Ends,
                "pr" => Compare::Present,
                _ => return Err(wrong()),
            };
            let value = match compare {
                Compare::Present => Value::Null,
                _ => {
                    let word = words.next().ok_or_else(wrong)?;
                    let word = match word.as_str() {
                        "True" | "False" => word.to_ascii_lowercase(),
                        _ => word,
                    };
                    serde_json::from_str(&word).map_err(|_| wrong())?
                }
            };
            any.last_mut().ok_or_else(wrong)?.push(Test {
                place,
                compare,
                value,
            });
            match words.next().map(|word| word.to_ascii_lowercase()) {
                None => return Ok(Self(any)),
                Some(word) if word == "and" => {}
                Some(word) if word == "or" => any.push(Vec::new()),
                Some(_) => return Err(wrong()),
            }
        }
    }

    pub fn matches(&self, resource: &Value) -> bool {
        let holds = |test: &Test| test.matches(resource);
        self.0.iter().any(|all| all.iter().all(holds))
    }

    /// The field and value of a filter that is a single comparison with a text.
    pub fn exact(&self) -> Option<(&str, &str)> {
        let [all] = &self.0[..] else { return None };
        let [test] = &all[..] else { return None };
        let is_plain = test.place.part.is_none() && test.place.only.is_none();
        if !is_plain || test.compare != Compare::Equal {
            return None;
        }
        let mut names = ["userName", "externalId", "id", "value", "type"].into_iter();
        let name = names.find(|name| test.place.is(name))?;
        Some((name, test.value.as_str()?))
    }

    pub fn names(&self, field: &str) -> bool {
        self.0.iter().flatten().any(|test| test.place.is(field))
    }
}

impl Test {
    fn matches(&self, resource: &Value) -> bool {
        let values = self.place.values(resource);
        let has_case = ["id", "externalId"].iter().any(|name| self.place.is(name));
        let text = |value: &Value| {
            let text = match value {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            if has_case {
                text
            } else {
                text.to_lowercase()
            }
        };
        let wanted = text(&self.value);
        let is = |compare: fn(&str, &str) -> bool| {
            values.iter().any(|value| compare(&text(value), &wanted))
        };
        match self.compare {
            Compare::Equal => is(|there, wanted| there == wanted),
            Compare::NotEqual => !is(|there, wanted| there == wanted),
            Compare::Contains => is(|there, wanted| there.contains(wanted)),
            Compare::Starts => is(|there, wanted| there.starts_with(wanted)),
            Compare::Ends => is(|there, wanted| there.ends_with(wanted)),
            Compare::Present => !values.is_empty(),
        }
    }
}

/// Describes the fields that RelayOrb keeps.
pub fn schema(id: &str, name: &str, fields: &[&str]) -> Value {
    let plain = |name: &str, kind: &str| {
        json!({"name":name,"type":kind,"multiValued":false,"required":false,"caseExact":false,
            "mutability":"readWrite","returned":"default","uniqueness":"none"})
    };
    let mut all: Vec<Value> = fields
        .iter()
        .map(|field| {
            let mut about = plain(field, "string");
            match *field {
                "userName" => {
                    about["required"] = json!(true);
                    about["uniqueness"] = json!("server");
                }
                "externalId" => about["caseExact"] = json!(true),
                "active" => about["type"] = json!("boolean"),
                "name" => {
                    about["type"] = json!("complex");
                    about["subAttributes"] = ["formatted", "givenName", "familyName"]
                        .map(|part| plain(part, "string"))
                        .into();
                }
                "emails" => {
                    about["type"] = json!("complex");
                    about["multiValued"] = json!(true);
                    about["subAttributes"] = json!([
                        plain("value", "string"),
                        plain("type", "string"),
                        plain("primary", "boolean")
                    ]);
                }
                _ => {}
            }
            about
        })
        .collect();
    if name == "Group" {
        all[0]["required"] = json!(true);
        all[0]["uniqueness"] = json!("server");
        let mut members = plain("members", "complex");
        members["multiValued"] = json!(true);
        members["subAttributes"] = json!([plain("value", "string"), plain("display", "string")]);
        all.push(members);
    }
    json!({"schemas":["urn:ietf:params:scim:schemas:core:2.0:Schema"],"id":id,"name":name,
        "attributes":all})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patched(mut user: Value, operations: Value) -> Value {
        let edits = super::operations(&json!({"Operations":operations})).unwrap();
        for edit in &edits {
            patch(&mut user, edit).unwrap();
        }
        super::user(&user).unwrap()
    }

    #[test]
    fn filters_find_what_directories_look_for() {
        let user = json!({"id":"A1","userName":"Ada@example.com","active":true,
            "emails":[{"type":"work","value":"ada@example.com"},{"type":"home","value":"a@b.c"}],
            "members":[{"value":"u1"}]});
        for (filter, matches) in [
            (r#"userName eq "ada@EXAMPLE.com""#, true),
            (r#"username Eq "ada""#, false),
            (r#"id eq "a1""#, false),
            (r#"emails[type eq "work"].value eq "ada@example.com""#, true),
            (r#"emails[type eq "work"].value eq "a@b.c""#, false),
            (r#"emails eq "a@b.c" and active eq true"#, true),
            (r#"emails.value co "nobody" or userName sw "ada""#, true),
            (r#"members[value eq "u1"] pr and nickName pr"#, false),
            (
                r#"urn:ietf:params:scim:schemas:core:2.0:User:userName ew ".com""#,
                true,
            ),
            (r#"active eq False"#, false),
            (r#"userName ne "x \" y""#, true),
        ] {
            let parsed = Filter::parse(filter).unwrap();
            assert_eq!(parsed.matches(&user), matches, "{filter}");
        }
        for filter in [
            "",
            "userName",
            "userName eq",
            "userName eq x",
            r#"userName eq "x"#,
            r#"(userName eq "x")"#,
            r#"not userName pr"#,
            r#"userName gt "x""#,
        ] {
            assert!(Filter::parse(filter).is_err(), "{filter}");
        }
    }

    #[test]
    fn changes_from_each_directory_work() {
        let ada = json!({"userName":"ada","active":true,"name":{"givenName":"Ada"},
            "emails":[{"type":"work","value":"ada@example.com","primary":true}]});
        // Microsoft Entra, with and without its flag for the standard.
        let entra = patched(
            ada.clone(),
            json!([
            {"op":"Replace","path":"active","value":"False"},
            {"op":"Replace","path":"emails[type eq \"work\"].value","value":"ada@new.com"},
            {"op":"Add","path":"name.familyName","value":"L"},
            {"op":"Add","path":"urn:ietf:params:scim:schemas:extension:enterprise:2.0:User:department","value":"x"},
            {"op":"Add","path":"emails[type eq \"home\"].value","value":"a@home.com"}]),
        );
        assert_eq!(
            entra,
            json!({"userName":"ada","active":false,
            "name":{"givenName":"Ada","familyName":"L"},"emails":[
            {"value":"ada@new.com","type":"work","primary":true},{"value":"a@home.com","type":"home"}]})
        );
        let flagged = json!([{"op":"replace","value":{"displayName":"Ada L","name.givenName":"A",
            "urn:ietf:params:scim:schemas:extension:enterprise:2.0:User:employeeNumber":"1"}}]);
        let flagged = patched(ada.clone(), flagged);
        assert_eq!(
            (&flagged["displayName"], &flagged["name"]),
            (&json!("Ada L"), &json!({"givenName":"A"}))
        );
        // Okta.
        let okta = patched(
            ada.clone(),
            json!([{"op":"replace","value":{"active":false}}]),
        );
        assert_eq!(okta["active"], false);
        let bare = patched(
            ada,
            json!([{"op":"remove","path":"emails"},{"op":"remove","path":"name.givenName"}]),
        );
        assert_eq!((&bare["emails"], &bare["name"]), (&json!([]), &json!({})));
    }

    #[test]
    fn members_change_in_every_form() {
        let read = |operation: Value| {
            let edits = operations(&json!({"Operations":[operation]})).unwrap();
            let part = members(&edits[0]).unwrap().unwrap();
            (part.only, part.add.join(","), part.remove.join(","))
        };
        let list = json!([{"$ref":null,"value":"b"},{"value":"a"}]);
        let text = str::to_owned;
        for (operation, expected) in [
            (
                json!({"op":"Add","path":"members","value":list}),
                (false, text("a,b"), text("")),
            ),
            (
                json!({"op":"Remove","path":"members","value":list}),
                (false, text(""), text("a,b")),
            ),
            (
                json!({"op":"remove","path":"members[value eq \"a\"]"}),
                (false, text(""), text("a")),
            ),
            (
                json!({"op":"remove","path":"members","value":[]}),
                (false, text(""), text("")),
            ),
            (
                json!({"op":"remove","path":"members"}),
                (true, text(""), text("")),
            ),
            (
                json!({"op":"replace","value":{"members":list}}),
                (true, text("a,b"), text("")),
            ),
        ] {
            assert_eq!(read(operation.clone()), expected, "{operation}");
        }
    }
}
