//! What a key can ask about itself: what it may use, its limits, and what is left of them.

use std::sync::Arc;

use anyhow::Result;
use axum::{
    extract::{rejection::QueryRejection, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{
    config::{self, Api, Limits, Route},
    http::{database, error, granted_routes, internal, sent_key, unauthorized, Gateway},
    ledger::{totals_with, Caller, Ledger, RequestFilter, Scope, Totals},
    litellm::admin_api::{self, is_admin},
    media::MediaPrices,
    people::{self, Actor, Team, User},
};
use crate::{show::format_utc, store::now_ms};

pub fn router() -> Router<Arc<Gateway>> {
    Router::new().route("/key", get(own))
}

/// Where LiteLLM's clients ask.
pub fn router_for_litellm() -> Router<Arc<Gateway>> {
    Router::new()
        .route("/key/info", get(info))
        .route("/global/spend", get(whole_spend))
        .route("/spend/logs", get(spend_logs))
        .route("/team/info", get(team_info))
        .route("/user/info", get(user_info))
        .route("/model/info", get(model_info))
        .route("/v1/model/info", get(model_info))
        .merge(admin_api::router())
}

/// The models that a key can use, as LiteLLM describes them. Prices are in dollars per token.
/// What a model of a provider that offers everything is for, as its prices tell.
fn by_price(route: &Route) -> Option<&'static str> {
    if super::videos::offers(route) {
        return Some("video_generation");
    }
    if route.format().is_some() {
        return None;
    }
    if route.model.contains("rerank") {
        return Some("rerank");
    }
    // The price list gives models for embeddings an output of one token.
    let is_listed = route.listing.is_some() && route.prices.media.is_none();
    if route.model.contains("moderation") {
        return Some("moderation");
    }
    let embeds = route.model.contains("embed") || is_listed && route.max_output_tokens == 1;
    if embeds && route.supports(Api::Embeddings) {
        return Some("embedding");
    }
    let writes = route.prices.output_rate().is_some_and(|rate| rate > 0);
    let media = route.prices.media.as_deref();
    let has = |rate: fn(&MediaPrices) -> bool| media.is_some_and(rate);
    if has(|media| media.audio_micros_per_hour.is_some())
        || has(|media| media.audio_input_micros_per_million.is_some())
            && route.model.contains("transcribe")
    {
        return Some("audio_transcription");
    }
    if writes {
        return None;
    }
    if has(|media| {
        !media.micros_per_image.is_empty() || media.image_output_micros_per_million.is_some()
    }) {
        return Some("image_generation");
    }
    if has(|media| {
        media.characters_micros_per_million.is_some()
            || media.audio_output_micros_per_million.is_some()
    }) {
        return Some("audio_speech");
    }
    if has(|media| media.micros_per_page.is_some()) {
        return Some("ocr");
    }
    if has(|media| media.rerank_micros_per_search.is_some()) {
        return Some("rerank");
    }
    let reads = route.prices.input_rate().is_some_and(|rate| rate > 0);
    (reads && route.supports(Api::Embeddings)).then_some("embedding")
}

async fn model_info(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let app = match state.app(&headers).await {
        Ok(Some(caller)) => caller.app,
        Ok(None) if is_admin(&state, &headers) => super::config::App {
            allowed_routes: vec!["*".to_owned()],
            ..Default::default()
        },
        Ok(None) => return unauthorized(Api::Chat),
        Err(_) => return internal(Api::Chat),
    };
    let live = state.live();
    let mut all = Vec::new();
    for (alias, routes) in granted_routes(&live, &app) {
        for (route, priced) in routes {
            let provider = route.provider.name();
            let mut info = json!({"id":alias,"db_model":false,"litellm_provider":provider});
            if let Some(priced) = priced {
                let mode = [
                    (Api::Chat, "chat"),
                    (Api::Embeddings, "embedding"),
                    (Api::Images, "image_generation"),
                    (Api::Speech, "audio_speech"),
                    (Api::Transcriptions, "audio_transcription"),
                    (Api::Rerank, "rerank"),
                ];
                // A provider with a format of its own offers several of these, one with each model.
                let suits = |api: Api| {
                    let media = priced.prices.media.as_deref();
                    let hears = media.is_some_and(|media| media.audio_micros_per_hour.is_some());
                    priced.format().is_none()
                        || match api {
                            Api::Speech => !hears,
                            Api::Embeddings => !priced.model.contains("rerank"),
                            _ => true,
                        }
                };
                let mode = mode
                    .iter()
                    .find(|(api, _)| priced.supports(*api) && suits(*api));
                let mode = mode.map(|(_, name)| *name);
                info["mode"] = json!(by_price(priced).or(mode));
                let tokens = |count: u32| (count > 0).then_some(count);
                info["max_input_tokens"] = json!(tokens(priced.context_tokens));
                info["max_output_tokens"] = json!(tokens(priced.max_output_tokens));
                info["max_tokens"] = info["max_output_tokens"].clone();
                let prices = json!(priced.prices);
                for (field, own) in [
                    ("input_cost_per_token", "input_micros_per_million"),
                    ("output_cost_per_token", "output_micros_per_million"),
                    (
                        "cache_read_input_token_cost",
                        "cache_read_micros_per_million",
                    ),
                    (
                        "cache_creation_input_token_cost",
                        "cache_write_micros_per_million",
                    ),
                ] {
                    let dollars = prices[own].as_f64().map(|micros| micros / 1e12);
                    info[field] = json!(dollars);
                }
            }
            all.push(json!({"model_name":alias,"model_info":info,
                "litellm_params":{"model":format!("{provider}/{}", route.model)}}));
        }
    }
    Json(json!({"data":all})).into_response()
}

/// Limits that a key's requests have to fit, with what was used of them.
type Rule = (Scope, Limits, Totals);

/// The limits of a key, of its user and of its team. Those of the whole gateway, of providers and
/// of tags are left out, because what others spend is nobody's business.
fn rules(ledger: &Ledger, caller: &Caller) -> Result<Vec<Rule>> {
    let (name, app, names) = (
        caller.name.clone(),
        caller.app.clone(),
        caller.names.clone(),
    );
    ledger.read(move |db| {
        let mut all = vec![(Scope::Key(name), app.limits(), app.per_model)];
        if let Some(user) = &app.user {
            let found = people::group::<User>(db, user)?.unwrap_or_default();
            all.push((Scope::User(user.clone()), found.limits, found.per_model));
        }
        if let Some(team) = &app.team {
            let mut found = people::group::<Team>(db, team)?.unwrap_or_default();
            all.push((Scope::Team(team.clone()), found.limits, found.per_model));
            if let Some(user) = &app.user {
                let own = found.members.remove(user).unwrap_or(found.per_member);
                let scope = Scope::Member(team.clone(), user.clone());
                all.push((scope, own, Default::default()));
            }
        }
        let mut rules = Vec::new();
        for (scope, limits, per_model) in all {
            for (model, limits) in per_model {
                rules.push((Scope::Model(Box::new(scope.clone()), model), limits));
            }
            // The key's own spending matters even without a limit.
            if limits.any() || matches!(scope, Scope::Key(_)) {
                rules.push((scope, limits));
            }
        }
        let scopes: Vec<Scope> = rules.iter().map(|(scope, _)| scope.clone()).collect();
        let totals = totals_with(db, &scopes, &names, now_ms())?;
        let rules = rules.into_iter().zip(totals);
        Ok(rules
            .map(|((scope, limits), totals)| (scope, limits, totals))
            .collect())
    })
}

/// The caller of a request with its rules, or the answer that refuses it.
async fn look_up(state: &Gateway, headers: &HeaderMap) -> Result<(Caller, Vec<Rule>), Response> {
    let broken = || {
        error(
            Api::Chat,
            StatusCode::SERVICE_UNAVAILABLE,
            "ledger_unavailable",
            "The spending ledger is unavailable.",
        )
    };
    let caller = state.app(headers).await.map_err(|_| broken())?;
    let caller = caller.ok_or_else(|| unauthorized(Api::Chat))?;
    let (ledger, asking) = (state.ledger.clone(), caller.clone());
    let rules = database(move || rules(&ledger, &asking)).await;
    Ok((caller, rules.map_err(|_| broken())?))
}

/// Each budget with what is left of it.
fn budgets(rules: &[Rule]) -> Vec<Value> {
    let each = rules.iter().flat_map(|(scope, limits, totals)| {
        let (kind, name) = scope.kind_and_name();
        totals.budgets(limits).map(move |(period, budget, spent)| {
            let left = budget
                .saturating_sub(spent)
                .saturating_sub(totals.held_micros)
                .max(0);
            json!({
                "scope": kind,
                "name": name,
                "period": period,
                "budget_micros": budget,
                "spent_micros": spent,
                "held_micros": totals.held_micros,
                "remaining_micros": left,
            })
        })
    });
    each.collect()
}

/// Each limit on how much runs per minute or at once.
fn rates(rules: &[Rule]) -> Vec<Value> {
    let each = rules.iter().filter_map(|(scope, limits, _)| {
        let (kind, name) = scope.kind_and_name();
        let rates = [
            (
                "requests_per_minute",
                limits.requests_per_minute.map(u64::from),
            ),
            ("tokens_per_minute", limits.tokens_per_minute),
            ("parallel_requests", limits.parallel_requests.map(u64::from)),
            (
                "tool_calls_per_minute",
                limits.tool_calls_per_minute.map(u64::from),
            ),
        ];
        let mut shown = json!({"scope": kind, "name": name});
        for (rate, most) in rates {
            if let Some(most) = most {
                shown[rate] = most.into();
            }
        }
        (shown.as_object()?.len() > 2).then_some(shown)
    });
    each.collect()
}

async fn own(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    let (caller, rules) = match look_up(&state, &headers).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let totals = rules
        .iter()
        .find(|(scope, ..)| matches!(scope, Scope::Key(_)));
    let totals = totals.map(|(.., totals)| *totals).unwrap_or_default();
    let budgets = budgets(&rules);
    let left = budgets
        .iter()
        .filter_map(|budget| budget["remaining_micros"].as_i64());
    Json(json!({
        "object": "key",
        "name": caller.name,
        "user": caller.app.user,
        "team": caller.app.team,
        "tags": caller.app.tags,
        "allowed_routes": caller.app.allowed_routes,
        "spent_micros": totals.spent_micros,
        "spent_today_micros": totals.spent_today_micros,
        "spent_this_week_micros": totals.spent_this_week_micros,
        "spent_this_month_micros": totals.spent_this_month_micros,
        "held_micros": totals.held_micros,
        // The least that any budget leaves. Null if nobody but the gateway sets one.
        "remaining_micros": left.min(),
        "budgets": budgets,
        "rate_limits": rates(&rules),
    }))
    .into_response()
}

#[derive(Deserialize)]
struct Asked {
    key: Option<String>,
}

/// The answer that LiteLLM gives, as far as the two have the same things.
async fn info(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(asked): Query<Asked>,
) -> Response {
    if let Some(key) = asked.key.clone().filter(|_| is_admin(&state, &headers)) {
        return admin_api::key_info(state, &headers, key).await;
    }
    let (caller, rules) = match look_up(&state, &headers).await {
        Ok(found) => found,
        Err(refused) => return refused,
    };
    let own = sent_key(&headers).map(hex::encode).unwrap_or_default();
    if let Some(other) = asked.key {
        // LiteLLM's clients may name a key by its digest.
        if hex::encode(config::digest(&other)) != own && other != own {
            return error(
                Api::Chat,
                StatusCode::FORBIDDEN,
                "not_your_key",
                "A key can only look itself up. The admin key can look up any.",
            );
        }
    }
    let dollars = |micros: i64| micros as f64 / 1_000_000.0;
    let app = &caller.app;
    let totals = rules
        .iter()
        .find(|(scope, ..)| matches!(scope, Scope::Key(_)));
    let totals = totals.map(|(.., totals)| *totals).unwrap_or_default();
    let budget = totals.budgets(&app.limits()).next();
    let (spent, most, period) = match budget {
        Some((period, budget, spent)) => (spent, Some(dollars(budget)), Some(period)),
        None => (totals.spent_micros, None, None),
    };
    let per_model: serde_json::Map<String, Value> = app
        .per_model
        .iter()
        .filter_map(|(model, limits)| {
            let (period, budget, _) = Totals::default().budgets(limits).next()?;
            let shown = json!({"budget_limit":dollars(budget),"time_period":duration(period)});
            Some((model.clone(), shown))
        })
        .collect();
    let mut metadata = app.metadata.clone();
    if !app.tags.is_empty() {
        metadata.insert("tags".to_owned(), json!(app.tags));
    }
    let raise = app
        .temporary_budget
        .filter(|raise| raise.until_ms > now_ms());
    if let Some(raise) = raise {
        let until = format_utc(raise.until_ms).replace(' ', "T") + "Z";
        metadata.insert(
            "temp_budget_increase".to_owned(),
            dollars(raise.add_micros).into(),
        );
        metadata.insert("temp_budget_expiry".to_owned(), until.into());
    }
    Json(json!({
        "key": own,
        "info": {
            "key_name": caller.name,
            "key_alias": caller.name,
            "spend": dollars(spent),
            "max_budget": most,
            "budget_duration": period.and_then(duration),
            "model_max_budget": per_model,
            "models": app.allowed_routes,
            "tpm_limit": app.limits().tokens_per_minute,
            "rpm_limit": app.limits().requests_per_minute,
            "max_parallel_requests": app.limits().parallel_requests,
            "user_id": app.user,
            "team_id": app.team,
            "metadata": metadata,
            "blocked": false,
        },
    }))
    .into_response()
}

#[derive(Deserialize)]
struct Whose {
    team_id: Option<String>,
    user_id: Option<String>,
}

/// The name behind an ID from before an import.
async fn real_name(
    state: &Arc<Gateway>,
    kind: &'static str,
    asked: Option<String>,
) -> Option<String> {
    let (state, asked) = (state.clone(), asked?);
    let known = database(move || {
        let known = admin_api::known_name(&state, kind, asked.clone());
        Ok(known.unwrap_or(asked))
    });
    known.await.ok()
}

/// What a key's team or user has spent and may spend, in LiteLLM's words.
async fn shared(
    state: &Gateway,
    headers: &HeaderMap,
    asked: Option<String>,
    id: &str,
    own: impl Fn(&config::App) -> Option<String>,
    scope: impl Fn(String) -> Scope,
) -> Result<(String, Value), Response> {
    let caller = match state.app(headers).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return Err(unauthorized(Api::Chat)),
        Err(_) => return Err(internal(Api::Chat)),
    };
    let name = own(&caller.app).filter(|own| asked.is_none_or(|asked| asked == *own));
    let Some(name) = name else {
        return Err(error(
            Api::Chat,
            StatusCode::FORBIDDEN,
            "not_yours",
            "A key can only look up its own team and user. The admin key can look up any.",
        ));
    };
    let (scope, wanted, names) = (scope(name.clone()), name.clone(), caller.names.clone());
    let found = state.ledger.clone();
    let found = database(move || {
        found.read(move |db| {
            let (limits, models) = match &scope {
                Scope::Team(_) => {
                    let team = people::group::<Team>(db, &wanted)?.unwrap_or_default();
                    (team.limits, team.allowed_routes)
                }
                _ => {
                    let user = people::group::<User>(db, &wanted)?.unwrap_or_default();
                    (user.limits, user.allowed_routes)
                }
            };
            let totals = totals_with(db, &[scope], &names, now_ms())?.swap_remove(0);
            Ok((limits, models, totals))
        })
    });
    let (limits, models, totals) = found.await.map_err(|_| internal(Api::Chat))?;
    let dollars = |micros: i64| micros as f64 / 1_000_000.0;
    let (spent, most, period) = match totals.budgets(&limits).next() {
        Some((period, budget, spent)) => (spent, Some(dollars(budget)), duration(period)),
        None => (totals.spent_micros, None, None),
    };
    let mut shown = json!({
        "spend": dollars(spent),
        "max_budget": most,
        "budget_duration": period,
        "models": models,
        "tpm_limit": limits.tokens_per_minute,
        "rpm_limit": limits.requests_per_minute,
        "max_parallel_requests": limits.parallel_requests,
    });
    shown[id] = json!(name);
    Ok((name, shown))
}

async fn team_info(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(whose): Query<Whose>,
) -> Response {
    if let Some(team) = whose.team_id.clone().filter(|_| is_admin(&state, &headers)) {
        return admin_api::team_info(state, &headers, team).await;
    }
    let own = |app: &config::App| app.team.clone();
    let asked = real_name(&state, "team", whose.team_id).await;
    match shared(&state, &headers, asked, "team_id", own, Scope::Team).await {
        Ok((name, mut team)) => {
            team["team_alias"] = json!(name);
            Json(json!({"team_id":name,"team_info":team})).into_response()
        }
        Err(refused) => refused,
    }
}

async fn user_info(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    Query(whose): Query<Whose>,
) -> Response {
    if let Some(user) = whose.user_id.clone().filter(|_| is_admin(&state, &headers)) {
        return admin_api::user_info(state, &headers, user).await;
    }
    let own = |app: &config::App| app.user.clone();
    let asked = real_name(&state, "user", whose.user_id).await;
    match shared(&state, &headers, asked, "user_id", own, Scope::User).await {
        Ok((name, user)) => Json(json!({"user_id":name,"user_info":user})).into_response(),
        Err(refused) => refused,
    }
}

/// What everything together has cost, for the admin key.
async fn whole_spend(State(state): State<Arc<Gateway>>, headers: HeaderMap) -> Response {
    if !is_admin(&state, &headers) {
        return admin_api::admins_only();
    }
    let ledger = state.ledger.clone();
    let found = database(move || ledger.whole()).await;
    let Ok((whole, totals)) = found else {
        return internal(Api::Chat);
    };
    let budget = totals.budgets(&whole.limits).next();
    let most = budget.map(|(_, budget, _)| budget as f64 / 1_000_000.0);
    let spent = totals.spent_micros as f64 / 1_000_000.0;
    Json(json!({"spend":spent,"max_budget":most})).into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LogsAsked {
    /// The name of a key, its digest, or the key itself.
    api_key: Option<String>,
    request_id: Option<String>,
    user_id: Option<String>,
    team_id: Option<String>,
    /// Days such as 2027-01-31. The last one counts as a whole.
    start_date: Option<String>,
    end_date: Option<String>,
    limit: Option<u32>,
}

/// Requests in the form of LiteLLM's spend logs: all of them for the admin key, and for other keys
/// their own.
async fn spend_logs(
    State(state): State<Arc<Gateway>>,
    headers: HeaderMap,
    asked: Result<Query<LogsAsked>, QueryRejection>,
) -> Response {
    let asked = match asked {
        Ok(Query(asked)) => asked,
        Err(err) => {
            let status = StatusCode::BAD_REQUEST;
            return error(Api::Chat, status, "invalid_request", &err.body_text());
        }
    };
    let app = if is_admin(&state, &headers) {
        None
    } else {
        match state.app(&headers).await {
            Ok(Some(caller)) => Some(caller.name),
            Ok(None) => return unauthorized(Api::Chat),
            Err(_) => return internal(Api::Chat),
        }
    };
    let app = match asked.api_key {
        Some(key) => {
            let state = state.clone();
            let found = database(move || Ok(admin_api::name_of(&state, &key))).await;
            let Ok(wanted) = found else {
                return internal(Api::Chat);
            };
            if app.is_some_and(|own| own != wanted) {
                let message = "A key sees only its own requests.";
                return error(Api::Chat, StatusCode::FORBIDDEN, "not_allowed", message);
            }
            Some(wanted)
        }
        None => app,
    };
    let mut days = [asked.start_date, asked.end_date]
        .map(|date| date.map(|date| super::prices::day_number(date.get(..10).unwrap_or(&date))));
    if days.contains(&Some(None)) {
        let status = StatusCode::BAD_REQUEST;
        let message = "Write dates as 2027-01-31.";
        return error(Api::Chat, status, "invalid_date", message);
    }
    const DAY_MS: i64 = 86_400_000;
    let filter = RequestFilter {
        app,
        id: asked.request_id,
        user: real_name(&state, "user", asked.user_id).await,
        team: real_name(&state, "team", asked.team_id).await,
        since_ms: days[0].take().flatten().map(|day| day * DAY_MS),
        until_ms: days[1].take().flatten().map(|day| (day + 1) * DAY_MS),
        limit: Some(asked.limit.unwrap_or(100)),
        ..RequestFilter::default()
    };
    let ledger = state.ledger.clone();
    let found = database(move || ledger.requests(&Actor::Operator("api"), filter)).await;
    let Ok(rows) = found else {
        return internal(Api::Chat);
    };
    let config = state.config();
    let time = |ms: i64| format_utc(ms).replace(' ', "T") + "Z";
    let shown = rows.into_iter().map(|row| {
        let usage = row.usage.unwrap_or_default();
        let ok = row.outcome == "completed";
        json!({
            "request_id": row.id,
            "api_key": row.app,
            "key_alias": row.app,
            "spend": row.cost_micros.unwrap_or(0) as f64 / 1_000_000.0,
            "prompt_tokens": usage.total_input(),
            "completion_tokens": usage.output,
            "total_tokens": usage.total_tokens(),
            "startTime": time(row.started_ms),
            "endTime": row.took_ms.map(|took| time(row.started_ms + took)),
            "model": row.model,
            "model_group": row.route.as_deref().map(|route| config.public_name(route)),
            "custom_llm_provider": row.provider,
            "user": row.user,
            "team_id": row.team,
            "end_user": row.customer,
            "request_tags": row.tags,
            "status": if ok { "success" } else { row.outcome.as_str() },
        })
    });
    Json(shown.collect::<Vec<_>>()).into_response()
}

/// A period in LiteLLM's words. A lifetime has none.
fn duration(period: &str) -> Option<&'static str> {
    match period {
        "daily" => Some("1d"),
        "weekly" => Some("7d"),
        "monthly" => Some("1mo"),
        _ => None,
    }
}
