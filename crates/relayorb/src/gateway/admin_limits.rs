//! The part of the dashboard's API that is about customers, tags, groups of models, spending that
//! starts again, and tables for spreadsheets.

use std::{fmt::Write, sync::Arc};

use anyhow::{bail, ensure, Result};
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Extension, Router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    admin::{change, forbidden, parse, put_group, read, remove},
    admin_setup::{put_addition, remove_addition},
    http::Gateway,
    ledger::{Ledger, Scope, UsageRow},
    live::ModelGroup,
    observe::alerts,
    people::{Actor, Customer, Group, GroupRecord, Organization, Tag, Team, User},
};
use crate::show::format_utc;

pub fn router() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/admin/api/organizations", get(organizations))
        .route(
            "/admin/api/organizations/{name}",
            put(put_organization).delete(remove_organization),
        )
        .route("/admin/api/customers", get(customers))
        .route(
            "/admin/api/customers/{name}",
            put(put_customer).delete(remove_customer),
        )
        .route("/admin/api/tags", get(tags))
        .route("/admin/api/tags/{name}", put(put_tag).delete(remove_tag))
        .route(
            "/admin/api/model-groups/{name}",
            put(put_models).delete(remove_models),
        )
        .route("/admin/api/budgets", get(budgets))
        .route("/admin/api/reset", post(reset))
}

/// Every budget there is, with the fullest first.
async fn budgets(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    if !actor.sees_everything() {
        return forbidden();
    }
    read(move || {
        let mut all = alerts::budgets(&state.config(), &state.ledger, None)?;
        let used = |budget: &alerts::Budget| {
            let left = budget.remaining().max(0) as f64;
            left / budget.limit.max(1) as f64
        };
        all.sort_by(|one, other| used(one).total_cmp(&used(other)));
        let shown = all.iter().map(|budget| {
            let (kind, name) = budget.kind_and_name();
            json!({
                "scope": kind,
                "name": name,
                "period": budget.period,
                "budget_micros": budget.limit,
                "spent_micros": budget.spent,
                "remaining_micros": budget.remaining().max(0),
            })
        });
        Ok(shown.collect::<Vec<_>>())
    })
    .await
}

async fn list<G: Group + Serialize + Send + 'static>(
    state: Arc<Gateway>,
    actor: Actor,
) -> Response {
    if !actor.sees_everything() {
        return forbidden();
    }
    read(move || state.ledger.groups::<G>()).await
}

/// Those who run one see it with its limits, so that they know what they can divide.
async fn organizations(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    read(move || {
        let mut all = state.ledger.groups::<Organization>()?;
        all.retain(|one| actor.sees_everything() || actor.runs(&one.name));
        if all.is_empty() {
            return Ok(Vec::new());
        }
        let teams = state.ledger.groups::<Team>()?;
        let users = state.ledger.groups::<User>()?;
        let shown = all.into_iter().map(|one| {
            let is_in = |team: &&GroupRecord<Team>| {
                team.settings.organization.as_deref() == Some(one.name.as_str())
            };
            let teams: Vec<_> = teams.iter().filter(is_in).map(|team| &team.name).collect();
            let runs = |user: &&GroupRecord<User>| user.settings.organizations.contains(&one.name);
            let admins: Vec<_> = users.iter().filter(runs).map(|user| &user.name).collect();
            json!({"organization":one,"teams":teams,"admins":admins})
        });
        Ok(shown.collect::<Vec<_>>())
    })
    .await
}

async fn put_organization(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_group::<Organization>(state, actor, name, body).await
}

async fn remove_organization(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove::<Organization>(state, actor, name).await
}

async fn customers(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
) -> Response {
    list::<Customer>(state, actor).await
}

async fn put_customer(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_group::<Customer>(state, actor, name, body).await
}

async fn remove_customer(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove::<Customer>(state, actor, name).await
}

async fn tags(State(state): State<Arc<Gateway>>, Extension(actor): Extension<Actor>) -> Response {
    list::<Tag>(state, actor).await
}

async fn put_tag(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_group::<Tag>(state, actor, name, body).await
}

async fn remove_tag(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove::<Tag>(state, actor, name).await
}

async fn put_models(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
    body: Bytes,
) -> Response {
    put_addition::<ModelGroup>(state, actor, name, body).await
}

async fn remove_models(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    Path(name): Path<String>,
) -> Response {
    remove_addition(state, actor, "models", name).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reset {
    kind: String,
    #[serde(default)]
    name: String,
}

/// Checks that something with limits exists, before its spending starts again.
pub fn scope(ledger: &Ledger, kind: &str, name: &str, in_config: bool) -> Result<Scope> {
    let owned = name.to_owned();
    let (scope, exists) = match kind {
        "key" => (
            Scope::Key(owned),
            in_config || ledger.keys()?.iter().any(|key| key.name == name),
        ),
        "user" => (Scope::User(owned), ledger.has_group::<User>(name)?),
        "team" => (Scope::Team(owned), ledger.has_group::<Team>(name)?),
        "organization" => (
            Scope::Organization(owned),
            ledger.has_group::<Organization>(name)?,
        ),
        // These two spend without settings of their own.
        "customer" => (Scope::Customer(owned), !name.is_empty()),
        "tag" => (Scope::Tag(owned), !name.is_empty()),
        "team_member" => match name.split_once('/') {
            Some((team, user)) => (
                Scope::Member(team.to_owned(), user.to_owned()),
                ledger.has_group::<Team>(team)?,
            ),
            None => bail!("name a member as TEAM/USER"),
        },
        "provider" => (Scope::Provider(owned), super::config::is_provider(name)),
        "gateway" => (Scope::Everything, true),
        _ => bail!("kind must be key, user, team, team_member, organization, customer, tag, provider or gateway"),
    };
    ensure!(exists, "there is no {kind} named {name}");
    Ok(scope)
}

async fn reset(
    State(state): State<Arc<Gateway>>,
    Extension(actor): Extension<Actor>,
    body: Bytes,
) -> Response {
    if !actor.is_admin() {
        return forbidden();
    }
    let Reset { kind, name } = match parse(&body) {
        Ok(reset) => reset,
        Err(refused) => return *refused,
    };
    change(StatusCode::OK, move || {
        let in_config = state.file.apps.contains_key(&name);
        let scope = scope(&state.ledger, &kind, &name, in_config)?;
        state.ledger.reset_spending(&actor, scope)?;
        Ok(json!({"name":name}))
    })
    .await
}

/// Usage as a table that spreadsheets open.
pub fn csv(rows: &[UsageRow]) -> Response {
    let headers = [
        (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
        (
            header::CONTENT_DISPOSITION,
            "attachment; filename=\"usage.csv\"",
        ),
    ];
    (headers, table(rows)).into_response()
}

pub fn table(rows: &[UsageRow]) -> String {
    let is_split = rows.iter().any(|row| row.split.is_some());
    let split = if is_split { ",split" } else { "" };
    let mut text = format!("day,name{split},requests,input_tokens,output_tokens,spent_usd\r\n");
    for row in rows {
        let day = format_utc(row.day * 86_400_000);
        // Writing to a string can't fail.
        let _ = write!(
            text,
            "{},{}{},{},{},{},{}.{:06}\r\n",
            &day[..10],
            cell(&row.name),
            row.split
                .as_ref()
                .map_or(String::new(), |split| format!(",{}", cell(split))),
            row.requests,
            row.input_tokens,
            row.output_tokens,
            row.spent_micros / 1_000_000,
            row.spent_micros % 1_000_000,
        );
    }
    text
}

/// One field of the table. Customers choose their own names, so a name that a spreadsheet would
/// run as a formula gets a quote in front.
fn cell(text: &str) -> String {
    let safe = match text.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{text}"),
        _ => text.to_owned(),
    };
    match safe.contains([',', '"', '\n', '\r']) {
        true => format!("\"{}\"", safe.replace('"', "\"\"")),
        false => safe,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_is_safe_to_open_in_a_spreadsheet() {
        let row = |name: &str, spent_micros| UsageRow {
            date: "2026-01-02".to_owned(),
            split: None,
            day: 20_000,
            name: name.to_owned(),
            requests: 2,
            input_tokens: 3,
            output_tokens: 4,
            spent_micros,
        };
        let text = table(&[row("a \"b\", c", 1_500_000), row("=1+1", 7)]);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[1], "2024-10-04,\"a \"\"b\"\", c\",2,3,4,1.500000");
        assert_eq!(lines[2], "2024-10-04,'=1+1,2,3,4,0.000007");
    }
}
