//! One message to an agent, from the budget's yes to the end of the task, and all that can be
//! asked about a task after that.

use std::{collections::BTreeSet, sync::Arc, time::Duration};

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use futures_util::StreamExt;
use serde_json::{json, Value};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::{
    account::{Account, Heard},
    chain::{self, Link},
    push,
    settings::{Agent, Handling},
    store::{self, End, Task},
    upstream::{account_name, forwarded, Card, Contact, DEFAULT_SILENCE},
    wire::{self, Answer, Method, Problem, Tally},
};
use crate::{
    gateway::{
        config::Api,
        guard::{Guard, Stop, Stream, Who},
        http::{complain, sent_key, Gateway},
        ledger::{Admission, Caller, Claim, Finish, Ledger, Served, AGENTS, AGENT_PREFIX},
        mcp::{self, Failure},
        observe::{TraceParent, Try, Watch},
    },
    store::now_ms,
};

/// What a caller can say about the cost of one message, in dollars.
pub const MAX_COST_HEADER: &str = "x-relayorb-max-usd";
/// The header in which an agent gets its pass, and in which it can send it back.
pub const PASS_HEADER: &str = "x-relayorb-pass";
/// How often a task is looked at for a client that wants a stream from an agent without one.
const LOOK: Duration = Duration::from_secs(1);

/// Who asks, and about which agent.
#[derive(Clone)]
pub struct Visit {
    pub state: Arc<Gateway>,
    pub caller: Caller,
    pub headers: HeaderMap,
    pub name: String,
    pub agent: Agent,
    /// What stand-ins for hidden texts are made with.
    pub secret: [u8; 32],
}

/// What comes back from a message or a subscription.
pub struct Flow {
    /// The request in the ledger, if there is one.
    pub id: Option<String>,
    pub events: mpsc::Receiver<Answer>,
}

fn internal(err: &anyhow::Error) -> Problem {
    complain(&format!("{err:#}"));
    Problem::new(
        wire::INTERNAL,
        "RelayOrb could not complete a local accounting operation.",
    )
}

fn stopped(stop: Stop) -> Problem {
    Problem::refused(stop.code, stop.status(), stop.message)
}

/// Says what is wrong with an agent, and who can do something about it.
fn failed(name: &str, failure: &Failure, link: Option<String>) -> Problem {
    match (failure, link) {
        (Failure::SignIn(_), Some(link)) => {
            let mut problem = Problem::refused(
                "sign_in_required",
                StatusCode::UNAUTHORIZED,
                format!(
                    "Someone has to sign in to the agent {name} first. Open this link, and then \
                     try again: {link}"
                ),
            );
            problem.data = Some(Box::new(
                json!([{"@type":"type.googleapis.com/google.rpc.ErrorInfo",
                "reason":"SIGN_IN_REQUIRED","domain":"relayorb.com",
                "metadata":{"sign_in_url":link}}]),
            ));
            problem
        }
        (Failure::TimedOut(_), _) => Problem::refused(
            "agent_timeout",
            StatusCode::GATEWAY_TIMEOUT,
            format!("The agent {name} can't be used: {failure}."),
        ),
        _ => Problem::refused(
            "agent_unreachable",
            StatusCode::BAD_GATEWAY,
            format!("The agent {name} can't be used: {failure}."),
        ),
    }
}

/// How a request ends in the ledger, by the state of its task.
fn ending(state: &str) -> &'static str {
    match state {
        "TASK_STATE_COMPLETED" => "completed",
        "TASK_STATE_FAILED" => "task_failed",
        "TASK_STATE_CANCELED" => "task_canceled",
        "TASK_STATE_REJECTED" => "task_rejected",
        "TASK_STATE_INPUT_REQUIRED" => "input_required",
        _ => "task_open",
    }
}

/// Whether the agent has done all it will do for a message.
fn is_over(state: &str) -> bool {
    ending(state) != "task_open"
}

/// Settles a message's reservation, and tells the logs about it, whatever happens to it.
struct Bill {
    ledger: Ledger,
    id: String,
    reserved: i64,
    paid: bool,
    follow: Try,
}

impl Bill {
    fn settle(&mut self, outcome: &'static str, cost: i64) {
        self.paid = true;
        self.follow.settled(outcome, None, cost);
        let _ = self.ledger.finish(Finish {
            id: self.id.clone(),
            outcome,
            usage: None,
            tokens: 0,
            cost,
            counts_for: Vec::new(),
        });
    }
}

impl Drop for Bill {
    fn drop(&mut self) {
        if !self.paid {
            self.settle("interrupted_estimate", self.reserved);
        }
    }
}

impl Visit {
    pub fn new(
        state: Arc<Gateway>,
        caller: Caller,
        headers: HeaderMap,
        name: String,
        agent: Agent,
    ) -> Self {
        Self {
            secret: sent_key(&mcp::with_own_key(&headers)).unwrap_or_default(),
            state,
            caller,
            headers,
            name,
            agent,
        }
    }

    pub fn handling(&self) -> Handling {
        self.state.config().a2a.clone().unwrap_or_default()
    }

    pub fn owner(&self) -> String {
        store::owner(&self.caller)
    }

    /// Whose sign-in to the agent is used. All keys of a person share it.
    fn account(&self) -> String {
        match &self.caller.app.user {
            Some(user) => format!("user:{user}"),
            None => format!("key:{}", self.caller.name),
        }
    }

    pub fn contact(&self, more: HeaderMap) -> Contact<'_> {
        let mut headers = forwarded(&self.name, &self.agent, &self.headers);
        headers.extend(more);
        Contact {
            hub: &self.state.a2a,
            accounts: &self.state.mcp,
            ledger: &self.state.ledger,
            name: &self.name,
            agent: &self.agent,
            owner: if self.agent.has_user_sign_in() {
                self.account()
            } else {
                String::new()
            },
            headers,
        }
    }

    /// Explains a failure, with a link to sign in if that helps.
    pub async fn explain(&self, failure: &Failure) -> Problem {
        let link = match failure {
            Failure::SignIn(_) if self.agent.has_user_sign_in() => {
                let name = account_name(&self.name);
                mcp::invite(&self.state, &self.headers, &name, &self.account())
                    .await
                    .ok()
            }
            _ => None,
        };
        failed(&self.name, failure, link)
    }

    /// Asks the agent something that costs nothing.
    pub async fn ask(&self, method: Method, params: Value) -> Answer {
        let contact = self.contact(HeaderMap::new());
        let asked = async {
            let card = contact.card().await?;
            contact.ask(&card, method, params).await
        };
        match asked.await {
            Ok(answer) => answer,
            Err(failure) => Err(self.explain(&failure).await),
        }
    }

    /// The caller, with the guardrails of the agent.
    fn guarded_caller(&self) -> Caller {
        let mut caller = self.caller.clone();
        caller
            .guardrails
            .extend(self.agent.guardrails.iter().cloned());
        caller
    }

    fn alias(&self) -> String {
        format!("{AGENT_PREFIX}{}", self.name)
    }

    pub fn guard(&self) -> Result<Option<Arc<Guard>>, Stop> {
        let who = Who {
            key: self.caller.name.clone(),
            team: self.caller.app.team.clone(),
            user: self.caller.app.user.clone(),
            model: self.alias(),
            id: Uuid::now_v7().to_string(),
        };
        let live = self.state.live();
        let named = self.guarded_caller().guardrails;
        (live.guards).choose(&named, &self.state.client, self.secret, who)
    }

    fn watch(&self, caller: &Caller, params: &Value, streams: bool) -> Watch {
        let watch = Watch::open(self.state.observer.as_ref(), Api::Agent, &self.headers);
        watch.caller(caller);
        watch.answered(StatusCode::OK);
        if watch.reads_content() {
            watch.request(&json!({"stream":streams,"messages":[{"role":"user",
                "content":wire::text(&params["message"])}]}));
        } else {
            watch.request(&json!({"stream":streams}));
        }
        watch
    }

    /// Writes down a message that isn't sent.
    fn refuse(
        &self,
        caller: &Caller,
        watch: &Watch,
        problem: Problem,
        guard: Option<&Arc<Guard>>,
    ) -> Problem {
        let code = problem.refusal.map_or("refused", |(code, _)| code);
        let served = Served {
            advice: "",
            provider: AGENTS,
            model: self.name.clone(),
        };
        let alias = self.alias();
        let selection = Some((alias.as_str(), Some(served)));
        let notes = guard.and_then(|guard| guard.notes());
        watch.answered(problem.status());
        watch.guarded(notes.as_ref());
        if let Ok(id) = self.state.ledger.reject(caller, code, selection) {
            if let Some(notes) = notes {
                self.state.ledger.note_guardrails(&id, &notes);
            }
            watch.refused(code, &id, Some(&self.name));
        }
        problem
    }

    /// Finds the caller's own task. Others look as if they weren't there.
    pub async fn task(&self, id: &str) -> Result<Task, Problem> {
        let (agent, wanted) = (self.name.clone(), id.to_owned());
        let found = self
            .state
            .ledger
            .peek(move |db| store::find(db, &agent, &wanted))
            .await
            .map_err(|err| internal(&err))?;
        found
            .filter(|task| task.owner == self.owner())
            .ok_or_else(|| Problem::no_task(id))
    }

    /// Takes in what the agent says about a task, and closes its request once it's over.
    pub async fn observe(&self, task: &Task, whole: &Value) -> Result<(), Problem> {
        let Some(state) = wire::state_of(&json!({"task":whole})) else {
            return Ok(());
        };
        let ends = is_over(&state) && !task.account.open.is_empty();
        if state == task.state && !ends {
            return Ok(());
        }
        let ledger = &self.state.ledger;
        let (agent, id) = (self.name.clone(), task.id.clone());
        let saved = if ends {
            let end = End {
                agent,
                settings: self.agent.clone(),
                task: id,
                outcome: Some(ending(&state)),
                heard: Heard::of(&json!({"task":whole}), &BTreeSet::new()),
                state,
                own: None,
            };
            let store = move |db: &mut _| store::end(db, &end).map(|_| ());
            ledger.store(store).await
        } else {
            let store = move |db: &mut _| store::change(db, &agent, &id, &state);
            ledger.store(store).await
        };
        saved.map_err(|err| internal(&err))
    }

    /// Checks a task that the agent described, and puts back what was hidden from it.
    pub async fn check(&self, id: &str, value: &mut Value) -> Result<(), Problem> {
        if let Some(guard) = self.guard().map_err(stopped)? {
            check_with(&guard, id, value).await?;
        }
        Ok(())
    }

    /// Reads a task from the agent, as it is now.
    pub async fn read(&self, task: &Task, mut params: Value) -> Answer {
        params["id"] = task.id.as_str().into();
        let mut now = match self.ask(Method::Get, params).await {
            Err(problem) if problem.code == wire::TASK_NOT_FOUND => {
                self.lose(task).await?;
                return Err(problem);
            }
            answer => answer?,
        };
        self.observe(task, &now).await?;
        self.check(&task.id, &mut now).await?;
        Ok(now)
    }

    /// Notes that the agent has forgotten a task, for instance because it was started again.
    /// False if there's nothing to note, or if it may still turn up.
    pub async fn lose(&self, task: &Task) -> Result<bool, Problem> {
        if wire::is_final(&task.state) || now_ms() - task.created_ms < 30_000 {
            return Ok(false);
        }
        let (agent, id) = (self.name.clone(), task.id.clone());
        let ledger = &self.state.ledger;
        let lost = ledger.store(move |db| store::lose(db, &agent, &id));
        lost.await.map_err(|err| internal(&err))?;
        Ok(true)
    }

    pub async fn cancel(&self, task: &Task, mut params: Value) -> Answer {
        params["id"] = task.id.as_str().into();
        let mut now = self.ask(Method::Cancel, params).await?;
        self.observe(task, &now).await?;
        self.check(&task.id, &mut now).await?;
        Ok(now)
    }

    /// Follows a task that is under way.
    pub async fn subscribe(self, task: Task) -> Result<Flow, Problem> {
        let guard = self.guard().map_err(stopped)?;
        if let Some(guard) = &guard {
            guard.recall_under(&task.id);
        }
        let contact = self.contact(HeaderMap::new());
        let card = match contact.card().await {
            Ok(card) => card,
            Err(failure) => return Err(self.explain(&failure).await),
        };
        let params = json!({"id":task.id});
        let mut upstream = None;
        if card.streams {
            match contact.listen(&card, Method::Subscribe, params).await {
                Ok(Ok(events)) => upstream = Some(events),
                Ok(Err(problem))
                    if matches!(problem.code, wire::UNSUPPORTED | wire::METHOD_NOT_FOUND) => {}
                Ok(Err(problem)) => return Err(problem),
                Err(failure) => return Err(self.explain(&failure).await),
            }
        }
        if upstream.is_none() && wire::is_final(&task.state) {
            return Err(Problem::new(
                wire::UNSUPPORTED,
                "This task is over, so there is nothing to follow. Get it instead.",
            ));
        }
        drop(contact);
        let (out, events) = mpsc::channel(32);
        tokio::spawn(async move {
            let mut checked = guard.map(|guard| Stream::new(guard, Api::Agent));
            let mut is_first = true;
            let Some(mut upstream) = upstream else {
                self.watch_for(&task, &out).await;
                return;
            };
            while let Some(event) = tokio::select! {
                event = upstream.next() => event,
                () = out.closed() => None,
            } {
                let event = match event {
                    Ok(Ok(event)) => event,
                    Ok(Err(problem)) => {
                        let _ = out.send(Err(problem)).await;
                        return;
                    }
                    Err(failure) => {
                        let _ = out.send(Err(self.explain(&failure).await)).await;
                        return;
                    }
                };
                if is_first && !event["task"].is_object() {
                    // A stream begins with the task as it is. Older agents don't send it.
                    if let Ok(now) = self.ask(Method::Get, json!({"id":task.id})).await {
                        let now = json!({"task":now});
                        if !give(filter(checked.as_mut(), now).await, &out).await {
                            return;
                        }
                    }
                }
                is_first = false;
                let ends = wire::state_of(&event).is_some_and(|state| is_over(&state));
                // The client first, because some agents only answer again after their stream.
                let goes_on = give(filter(checked.as_mut(), event).await, &out).await;
                if ends {
                    // Only the whole task says what it cost. It may have changed since.
                    let whole = self.ask(Method::Get, json!({"id":task.id})).await;
                    if let (Ok(whole), Ok(task)) = (whole, self.task(&task.id).await) {
                        let _ = self.observe(&task, &whole).await;
                    }
                }
                if !goes_on {
                    return;
                }
            }
            give(rest(checked.as_mut()).await, &out).await;
        });
        Ok(Flow { id: None, events })
    }

    /// Looks at a task again and again, for an agent that can't stream.
    async fn watch_for(&self, task: &Task, out: &mpsc::Sender<Answer>) {
        let mut last = Value::Null;
        while !out.is_closed() {
            let now = match self.read(task, json!({})).await {
                Ok(now) => now,
                Err(problem) => {
                    let _ = out.send(Err(problem)).await;
                    return;
                }
            };
            let state = wire::state_of(&json!({"task":now})).unwrap_or_default();
            if now != last {
                last.clone_from(&now);
                if out.send(Ok(json!({"task":now}))).await.is_err() {
                    return;
                }
            }
            if wire::pauses(&state) {
                return;
            }
            tokio::time::sleep(LOOK).await;
        }
    }

    /// Sends a message. The work goes on if the client leaves, because its task does.
    pub async fn send(self, mut params: Value, streams: bool) -> Result<Flow, Problem> {
        check_message(&params)?;
        let handling = self.handling();
        let owner = self.owner();
        let named = |place: &str| {
            let name = params.pointer(place).and_then(Value::as_str);
            name.filter(|name| !name.is_empty()).map(str::to_owned)
        };
        let before = match named("/message/taskId") {
            Some(id) => Some(self.task(&id).await?),
            None => None,
        };
        if let Some(context) = named("/message/contextId") {
            self.claim_context(&context, &owner).await?;
        }

        let id = Uuid::now_v7().to_string();
        let most = self.most(&handling)?;
        let link = self.link(&id, before.as_ref(), most);
        let mut caller = self.guarded_caller();
        let deep = self.caller.link.as_ref().map(|link| link.agents.clone());
        caller.link = Some(Arc::new(link.clone()));
        if self.agent.limits.any() {
            caller.shared_limits = Some((self.alias(), self.agent.limits.clone()));
        }

        // What people wrote only goes to logs once it's checked.
        let guard = match self.guard() {
            Ok(guard) => guard,
            Err(stop) => {
                let watch = self.watch(&caller, &Value::Null, streams);
                return Err(self.refuse(&caller, &watch, stopped(stop), None));
            }
        };
        let hidden_before = named("/message/taskId").or_else(|| named("/message/contextId"));
        if let Some(guard) = &guard {
            if let Some(name) = &hidden_before {
                guard.recall_under(name);
            }
            if let Err(stop) = guard.agent_message(&mut params).await {
                let watch = self.watch(&caller, &Value::Null, streams);
                return Err(self.refuse(&caller, &watch, stopped(stop), Some(guard)));
            }
        }
        let watch = self.watch(&caller, &params, streams);
        if self.agent.blocked {
            let message = format!("An admin has blocked the agent {}.", self.name);
            let problem = Problem::refused("agent_blocked", StatusCode::FORBIDDEN, message);
            return Err(self.refuse(&caller, &watch, problem, guard.as_ref()));
        }
        if let Some(agents) = deep.filter(|agents| agents.len() >= handling.max_depth as usize) {
            let message = format!(
                "{} agents are at work for each other already ({}), and that is the limit. This \
                 stops agents that call each other without end.",
                agents.len(),
                agents.join(" → ")
            );
            let problem = Problem::refused("chain_limit", StatusCode::FORBIDDEN, message);
            return Err(self.refuse(&caller, &watch, problem, guard.as_ref()));
        }

        // The gateway itself sends the news about a task, so the agent needn't be able to.
        let webhook = params["configuration"]
            .as_object_mut()
            .and_then(|it| it.shift_remove("taskPushNotificationConfig"))
            .filter(|it| it.is_object());
        if let Some(webhook) = &webhook {
            push::check(&self, webhook).await?;
        }

        let said = wire::text_bytes(&params["message"]);
        let mut bill = self
            .reserve(
                &id,
                &caller,
                &watch,
                self.agent.reserve(said),
                guard.as_ref(),
            )
            .await?;
        let mut headers = HeaderMap::new();
        let span = format!("00-{}-{}-01", link.trace, chain::span_of(&id));
        headers.extend(
            HeaderValue::from_str(&span)
                .ok()
                .map(|span| (axum::http::HeaderName::from_static("traceparent"), span)),
        );
        if self.agent.has_pass() {
            let issued = store::issue(
                &self.state.ledger,
                &self.state.file,
                &caller,
                link.inside(&id),
                &id,
                &self.name,
                handling.task_hours,
            );
            let pass = issued.await.and_then(|pass| {
                let mut pass = HeaderValue::from_str(&pass)?;
                pass.set_sensitive(true);
                Ok(pass)
            });
            match pass {
                Ok(pass) => headers.insert(PASS_HEADER, pass),
                Err(err) => {
                    bill.settle("ledger_error", 0);
                    return Err(internal(&err));
                }
            };
        }
        let (out, events) = mpsc::channel(32);
        let work = Work {
            started: before.as_ref().map(|task| task.created_ms),
            visit: self,
            params,
            streams,
            headers,
            link,
            owner,
            said,
            webhook,
            bill,
            guard,
            out,
            known: None,
            tally: Tally::default(),
            held: Vec::new(),
        };
        tokio::spawn(work.run());
        Ok(Flow {
            id: Some(id),
            events,
        })
    }

    async fn claim_context(&self, context: &str, owner: &str) -> Result<(), Problem> {
        let (agent, name, owner) = (self.name.clone(), context.to_owned(), owner.to_owned());
        if name.len() > 500 {
            return Err(Problem::new(
                wire::INVALID_PARAMS,
                "The contextId is too long.",
            ));
        }
        let own = self
            .state
            .ledger
            .store(move |db| store::claim_context(db, &agent, &name, &owner))
            .await
            .map_err(|err| internal(&err))?;
        match own {
            true => Ok(()),
            false => Err(Problem::new(
                wire::INVALID_PARAMS,
                "This contextId can't be used. Leave it out to begin a new conversation.",
            )),
        }
    }

    /// The most that the message may cost with everything it leads to, and how many calls.
    fn most(&self, handling: &Handling) -> Result<(Option<i64>, Option<u32>), Problem> {
        let asked = match self.headers.get(MAX_COST_HEADER) {
            None => None,
            Some(text) => {
                let amount = text.to_str().map_err(anyhow::Error::from);
                Some(amount.and_then(chain::dollars).map_err(|_| {
                    Problem::new(
                        wire::INVALID_PARAMS,
                        format!("{MAX_COST_HEADER} has to be an amount in dollars, such as 0.50"),
                    )
                })?)
            }
        };
        let own = self.agent.max_cost_micros;
        let cost = match (asked, own) {
            (Some(asked), Some(own)) => Some(asked.min(own)),
            (asked, own) => asked.or(own),
        };
        // Whatever an agent begins is counted at the top already.
        let usual = (self.caller.link.as_ref())
            .is_none_or(|link| link.agents.is_empty())
            .then_some(handling.max_calls);
        Ok((cost, self.agent.max_calls.or(usual)))
    }

    fn link(
        &self,
        id: &str,
        before: Option<&Task>,
        (most_micros, most_calls): (Option<i64>, Option<u32>),
    ) -> Link {
        // Another message about a task belongs to the same chain.
        let earlier = before.map(|task| Link {
            chain: task.link.chain.clone(),
            trace: task.link.trace.clone(),
            fences: (task.link.fences.iter())
                .filter(|fence| fence.path.is_empty())
                .cloned()
                .collect(),
            ..Link::default()
        });
        let own = self.caller.link.as_deref().or(earlier.as_ref());
        let trace = TraceParent::read(&self.headers).map(|parent| parent.trace);
        Link::enter(own, id, &self.name, most_micros, most_calls, trace)
    }

    async fn reserve(
        &self,
        id: &str,
        caller: &Caller,
        watch: &Watch,
        reserve: i64,
        guard: Option<&Arc<Guard>>,
    ) -> Result<Bill, Problem> {
        let notes = guard.and_then(|guard| guard.notes());
        let claim = Claim {
            retry_of: None,
            alias: self.alias(),
            served: Served {
                advice: "",
                provider: AGENTS,
                model: self.name.clone(),
            },
            reserve,
            record_shortfall: true,
            least: None,
        };
        let ledger = &self.state.ledger;
        let admission = ledger.admit_as(id.to_owned(), caller, claim).await;
        let no = |code, name: &str, message, status| {
            watch.answered(status);
            watch.refused(code, name, Some(&self.name));
            Err(Problem::refused(code, status, message))
        };
        match admission {
            Ok(Admission::Accepted(grant)) => {
                let follow = watch.agent(&grant.id, &self.name, reserve);
                if let Some(notes) = &notes {
                    ledger.note_guardrails(&grant.id, notes);
                    follow.guarded(Some(notes));
                }
                Ok(Bill {
                    ledger: ledger.clone(),
                    follow,
                    id: grant.id,
                    reserved: reserve,
                    paid: false,
                })
            }
            Ok(Admission::RateLimited(id, message)) => {
                let status = StatusCode::TOO_MANY_REQUESTS;
                no("rate_limited", &id, message, status)
            }
            Ok(Admission::Held(id, message)) => {
                no("over_budget", &id, message, StatusCode::PAYMENT_REQUIRED)
            }
            Ok(Admission::OverBudget(id, message, budget)) => {
                let refused = no("over_budget", &id, message, StatusCode::PAYMENT_REQUIRED);
                watch.over_budget(budget);
                refused
            }
            Ok(Admission::Blocked(id, message)) => {
                no("blocked", &id, message, StatusCode::FORBIDDEN)
            }
            Ok(Admission::Stopped(id, message)) => {
                no("chain_limit", &id, message, StatusCode::FORBIDDEN)
            }
            Ok(Admission::Revoked) => Err(Problem::refused(
                "invalid_api_key",
                StatusCode::UNAUTHORIZED,
                "This RelayOrb key doesn't work any more.",
            )),
            Err(err) => Err(internal(&err)),
        }
    }
}

fn check_message(params: &Value) -> Result<(), Problem> {
    let message = &params["message"];
    let wrong = |what: &str| Err(Problem::new(wire::INVALID_PARAMS, what));
    if !message.is_object() {
        return wrong("The request has no message.");
    }
    if message["messageId"].as_str().is_none_or(str::is_empty) {
        return wrong("The message needs a messageId.");
    }
    if message["parts"].as_array().is_none_or(Vec::is_empty) {
        return wrong("The message needs parts.");
    }
    for name in ["taskId", "contextId"] {
        if !(message[name].is_null() || message[name].is_string()) {
            return wrong("taskId and contextId are texts.");
        }
    }
    Ok(())
}

async fn check_with(guard: &Guard, id: &str, value: &mut Value) -> Result<(), Problem> {
    guard.recall_under(id);
    let mut event = json!({"task":value.take()});
    guard.agent_answer(&mut event).await.map_err(stopped)?;
    *value = event["task"].take();
    Ok(())
}

/// What of an event may go on, and why nothing after it does.
async fn filter(checked: Option<&mut Stream>, event: Value) -> (Vec<Value>, Option<Stop>) {
    match checked {
        None => (vec![event], None),
        Some(stream) => read(stream.step(vec![event.to_string()]).await),
    }
}

/// What guardrails still held when a stream ended.
async fn rest(checked: Option<&mut Stream>) -> (Vec<Value>, Option<Stop>) {
    match checked {
        None => (Vec::new(), None),
        Some(stream) => read(stream.rest().await),
    }
}

fn read((events, stop): (Vec<String>, Option<Stop>)) -> (Vec<Value>, Option<Stop>) {
    let events = events
        .iter()
        .filter_map(|event| serde_json::from_str(event).ok());
    (events.collect(), stop)
}

/// Sends events on. False if a guardrail ended the stream.
async fn give((events, stop): (Vec<Value>, Option<Stop>), out: &mpsc::Sender<Answer>) -> bool {
    let is_whole = stop.is_none();
    let events = events.into_iter().map(Ok);
    for answer in events.chain(stop.map(|stop| Err(stopped(stop)))) {
        let _ = out.send(answer).await;
    }
    is_whole
}

/// A message on its way.
struct Work {
    visit: Visit,
    params: Value,
    streams: bool,
    headers: HeaderMap,
    link: Link,
    owner: String,
    said: usize,
    webhook: Option<Value>,
    bill: Bill,
    guard: Option<Arc<Guard>>,
    out: mpsc::Sender<Answer>,
    /// When the task began, if it's an earlier one.
    started: Option<i64>,
    /// The task that the agent made of it.
    known: Option<String>,
    tally: Tally,
    /// The answer to a client that doesn't stream. It waits until the books are right.
    held: Vec<Answer>,
}

/// Why a message has no more answers.
enum Ending {
    Complete,
    Problem(Problem),
    Failure(Failure),
    Stopped,
}

impl Work {
    async fn run(mut self) {
        let mut checked = self
            .guard
            .clone()
            .map(|guard| Stream::new(guard, Api::Agent));
        let ending = self.follow(checked.as_mut()).await;
        self.close(ending).await;
    }

    async fn follow(&mut self, mut checked: Option<&mut Stream>) -> Ending {
        let visit = self.visit.clone();
        let contact = visit.contact(self.headers.clone());
        let card = match contact.card().await {
            Ok(card) => card,
            Err(failure) => return Ending::Failure(failure),
        };
        let params = self.params.take();
        if self.streams && card.streams {
            match contact.listen(&card, Method::Stream, params.clone()).await {
                Ok(Ok(mut events)) => {
                    while let Some(event) = events.next().await {
                        let event = match event {
                            Ok(Ok(event)) => event,
                            Ok(Err(problem)) => return Ending::Problem(problem),
                            Err(failure) => return Ending::Failure(failure),
                        };
                        if let Err(ending) = self.take_in(&event).await {
                            return ending;
                        }
                        if !give(filter(checked.as_deref_mut(), event).await, &self.out).await {
                            return Ending::Stopped;
                        }
                    }
                    return match give(rest(checked).await, &self.out).await {
                        true => Ending::Complete,
                        false => Ending::Stopped,
                    };
                }
                // Its card says more than it can do. It hasn't begun, so asking again is safe.
                Ok(Err(problem))
                    if matches!(problem.code, wire::UNSUPPORTED | wire::METHOD_NOT_FOUND) => {}
                Ok(Err(problem)) => return Ending::Problem(problem),
                Err(failure) => return Ending::Failure(failure),
            }
        }
        let event = match self.ask_once(&contact, &card, params).await {
            Ok(event) => event,
            Err(ending) => return ending,
        };
        if let Err(ending) = self.take_in(&event).await {
            return ending;
        }
        let (events, stop) = filter(checked, event).await;
        self.held.extend(events.into_iter().map(Ok));
        if let Some(stop) = stop {
            self.held.push(Err(stopped(stop)));
            return Ending::Stopped;
        }
        match self.streams {
            true => self.go_on().await,
            false => Ending::Complete,
        }
    }

    /// Looks at the task until it's done, for a client that wants a stream from an agent without
    /// one.
    async fn go_on(&mut self) -> Ending {
        let Some(id) = self.known.clone() else {
            return Ending::Complete;
        };
        let silence = self.visit.agent.timeout_seconds.unwrap_or(DEFAULT_SILENCE);
        let silence = Duration::from_secs(silence.into());
        let mut changed = tokio::time::Instant::now();
        let mut last = self.tally.whole["task"].clone();
        while !wire::state_of(&self.tally.whole).is_some_and(|state| wire::pauses(&state)) {
            for answer in std::mem::take(&mut self.held) {
                let _ = self.out.send(answer).await;
            }
            tokio::select! {
                () = tokio::time::sleep(LOOK) => {}
                () = self.out.closed() => return Ending::Complete,
            }
            if changed.elapsed() > silence {
                let message = format!(
                    "The agent {} has said nothing new for {} seconds. Its task {id} may still go \
                     on. Ask for it later.",
                    self.visit.name,
                    silence.as_secs()
                );
                let status = StatusCode::GATEWAY_TIMEOUT;
                let problem = Problem::refused("agent_timeout", status, message);
                self.held.push(Err(problem));
                return Ending::Complete;
            }
            let read = self.visit.ask(Method::Get, json!({"id":id})).await;
            let mut now = match read {
                Ok(now) if now == last => continue,
                Ok(now) => now,
                Err(problem) => {
                    self.held.push(Err(problem));
                    return Ending::Complete;
                }
            };
            last.clone_from(&now);
            changed = tokio::time::Instant::now();
            self.tally.add(&json!({"task":now}));
            let ends = wire::state_of(&self.tally.whole).is_some_and(|state| wire::pauses(&state));
            let mut checked = match ends {
                true => Err(None),
                false => self.visit.check(&id, &mut now).await.map_err(Some),
            };
            if checked.is_err() {
                // What the request says about guardrails is about this look only.
                now.clone_from(&last);
                checked = match &self.guard {
                    Some(guard) => check_with(guard, &id, &mut now).await.map_err(Some),
                    None => Ok(()),
                };
            }
            match checked {
                Ok(()) => self.held.push(Ok(json!({"task":now}))),
                Err(problem) => {
                    self.held.extend(problem.map(Err));
                    return Ending::Stopped;
                }
            }
        }
        Ending::Complete
    }

    async fn ask_once(
        &self,
        contact: &Contact<'_>,
        card: &Card,
        params: Value,
    ) -> Result<Value, Ending> {
        match contact.ask(card, Method::Send, params).await {
            Ok(Ok(answer)) if answer["task"].is_object() || answer["message"].is_object() => {
                Ok(answer)
            }
            Ok(Ok(_)) => Err(Ending::Problem(Problem::new(
                wire::INVALID_ANSWER,
                format!(
                    "The agent {} sent neither a message nor a task.",
                    self.visit.name
                ),
            ))),
            Ok(Err(problem)) => Err(Ending::Problem(problem)),
            Err(failure) => Err(Ending::Failure(failure)),
        }
    }

    /// Takes in one event.
    async fn take_in(&mut self, event: &Value) -> Result<(), Ending> {
        if self.tally.whole.is_null() {
            self.bill.follow.first_token();
        }
        self.tally.add(event);
        // Whoever gets the name of a task can ask about it at once.
        self.remember().await
    }

    /// Notes whose task and context it is, when the agent first names them.
    async fn remember(&mut self) -> Result<(), Ending> {
        if self.known.is_some() {
            return Ok(());
        }
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let task = &self.tally.whole["task"];
        let (id, context) = match task.is_object() {
            true => (text(&task["id"]), text(&task["contextId"])),
            false => (
                String::new(),
                text(&self.tally.whole["message"]["contextId"]),
            ),
        };
        let taken = || {
            Ending::Problem(Problem::new(
                wire::INVALID_ANSWER,
                format!(
                    "The agent {} answered with a task or a context that belongs to someone else.",
                    self.visit.name
                ),
            ))
        };
        if let Some(guard) = &self.guard {
            for name in [&id, &context].into_iter().filter(|name| !name.is_empty()) {
                guard.keep_under(name);
            }
        }
        if !context.is_empty()
            && self
                .visit
                .claim_context(&context, &self.owner)
                .await
                .is_err()
        {
            return Err(taken());
        }
        if id.is_empty() {
            return Ok(());
        }
        let now = now_ms();
        let state = wire::state_of(&self.tally.whole).unwrap_or_default();
        let task = Task {
            agent: self.visit.name.clone(),
            id: id.clone(),
            context,
            owner: self.owner.clone(),
            request: self.bill.id.clone(),
            link: self.link.clone(),
            // The end comes with what it cost.
            state: match is_over(&state) {
                true => "TASK_STATE_WORKING".to_owned(),
                false => state,
            },
            said_bytes: self.said as u64,
            created_ms: self.started.unwrap_or(now),
            updated_ms: now,
            account: Account::default(),
        };
        let kept = self
            .visit
            .state
            .ledger
            .store(move |db| store::keep(db, &task))
            .await;
        match kept {
            Ok(true) => {}
            Ok(false) => return Err(taken()),
            Err(err) => return Err(Ending::Problem(internal(&err))),
        }
        if let Some(webhook) = self.webhook.take() {
            if let Err(problem) = push::add(&self.visit, &id, webhook).await {
                complain(&format!(
                    "agent {}: no news about a task: {}",
                    self.visit.name, problem.message
                ));
            }
        }
        self.known = Some(id);
        Ok(())
    }

    async fn close(mut self, how: Ending) {
        let (name, agent) = (self.visit.name.clone(), self.visit.agent.clone());
        let state = wire::state_of(&self.tally.whole);
        let heard = !self.tally.whole.is_null();
        let goes_on = !state.as_deref().is_some_and(is_over);
        let written = match (&self.known, &state) {
            // The bill is only made when the agent is done.
            (Some(_), _) if goes_on && matches!(how, Ending::Complete | Ending::Failure(_)) => 0,
            (Some(id), Some(state)) => {
                let end = End {
                    agent: name.clone(),
                    settings: agent.clone(),
                    task: id.clone(),
                    outcome: (!goes_on).then(|| ending(state)),
                    state: state.clone(),
                    heard: self.tally.heard(),
                    own: Some(self.bill.id.clone()),
                };
                let ledger = &self.visit.state.ledger;
                let ended = ledger.store(move |db| store::end(db, &end)).await;
                ended.unwrap_or_else(|err| {
                    complain(&format!("{err:#}"));
                    Account::default().charge(&self.tally.heard())
                })
            }
            _ => Account::default().charge(&self.tally.heard()),
        };
        let cost = agent.cost(self.said, written);
        if let Some(guard) = &self.guard {
            if let Some(notes) = guard.notes() {
                self.bill.ledger.note_guardrails(&self.bill.id, &notes);
                self.bill.follow.guarded(Some(&notes));
            }
        }
        let text = wire::answer_text(&self.tally.whole);
        let shown = match &self.guard {
            Some(guard) => guard.hide_again(&text),
            None => text,
        };
        if heard && !matches!(how, Ending::Stopped) {
            let said = json!({"choices":[{"message":{"role":"assistant","content":shown}}]});
            self.bill
                .follow
                .answered(|transcript| transcript.read(&said));
        }
        let mut problem = None;
        let (outcome, cost) = match how {
            Ending::Complete => match state.as_deref().map(ending) {
                Some("task_open") => ("task_open", self.bill.reserved),
                Some("task_rejected") => ("task_rejected", 0),
                Some(outcome) => (outcome, cost),
                None if heard => ("completed", cost),
                None => {
                    problem = Some(Problem::new(
                        wire::INVALID_ANSWER,
                        format!("The agent {name} ended without an answer."),
                    ));
                    ("no_answer", 0)
                }
            },
            Ending::Stopped => ("guardrail_blocked", cost),
            Ending::Problem(its) => {
                problem = Some(its);
                ("agent_refused", if heard { cost } else { 0 })
            }
            Ending::Failure(failure) => {
                let ends = match &failure {
                    Failure::SignIn(_) => ("sign_in_required", 0),
                    // It may still be at work.
                    _ if self.known.is_some() && !(state.as_deref()).is_some_and(is_over) => {
                        ("task_open", self.bill.reserved)
                    }
                    Failure::TimedOut(_) => ("interrupted_estimate", self.bill.reserved),
                    Failure::Unreachable(_) if heard => {
                        ("interrupted_estimate", self.bill.reserved)
                    }
                    Failure::Unreachable(_) => ("unreachable", 0),
                };
                if matches!(failure, Failure::Unreachable(_)) {
                    self.visit.state.a2a.forget(&name);
                }
                problem = Some(self.visit.explain(&failure).await);
                ends
            }
        };
        if !matches!(
            outcome,
            "unreachable" | "interrupted_estimate" | "sign_in_required"
        ) {
            self.bill.follow.status(200);
        }
        self.bill.settle(outcome, cost);
        let goes_on = matches!(outcome, "task_open" | "interrupted_estimate");
        let request = self.bill.id.clone();
        let known = self.known.clone();
        let saved = self.visit.state.ledger.store(move |db| {
            if let (Some(id), Some(state)) = (&known, &state) {
                store::change(db, &name, id, state)?;
            }
            match goes_on {
                // The pass goes on working for as long as the agent may.
                true => Ok(()),
                false => store::expire(db, &request),
            }
        });
        if let Err(err) = saved.await {
            complain(&format!("{err:#}"));
        }
        if let (Some(id), "task_open") = (&self.known, outcome) {
            push::follow(&self.visit, id).await;
        }
        for answer in self.held.into_iter().chain(problem.map(Err)) {
            let _ = self.out.send(answer).await;
        }
    }
}
