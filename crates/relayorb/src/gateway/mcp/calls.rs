//! One call of a tool, from the budget's yes to the ledger's last entry.

use std::{
    sync::{
        atomic::{AtomicI64, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::http::{HeaderName, StatusCode};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::{
    hub::Visitor,
    settings::{Server, SEPARATOR},
    upstream::{Failure, FromServer, Link},
    wire::{self, Answer, RpcError},
};
use crate::gateway::{
    config::Api,
    guard::{Guard, Stop},
    http::{admit, guard_for, Gateway},
    ledger::{Admission, Claim, Finish, Ledger, Served, TOOLS},
    observe::{Try, Watch},
};

/// What the client gets to see of a call while it runs.
pub enum Out {
    Note(Value),
    Ask(Value, oneshot::Sender<Answer>),
    Done(Answer),
}

/// A request on its way to one server.
pub struct Work {
    pub name: String,
    pub server: Server,
    pub method: String,
    /// As the server knows them.
    pub params: Value,
    /// The parameters that the server wants to see in headers too, by their place.
    pub mirrored: Vec<(HeaderName, Vec<String>)>,
}

/// Settles a call's reservation, and tells the logs about it, whatever happens to the call.
struct Bill {
    ledger: Ledger,
    id: String,
    price: i64,
    paid: bool,
    follow: Try,
    spent: Arc<AtomicI64>,
}

impl Bill {
    fn settle(&mut self, outcome: &'static str, cost: i64) {
        self.paid = true;
        self.follow.settled(outcome, None, cost);
        self.spent.fetch_add(cost, Ordering::Relaxed);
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
            // The server may have done the work before the client hung up.
            self.follow.client_left();
            self.settle("interrupted_estimate", self.price);
        }
    }
}

/// Runs a request in a task of its own, so that a client that hangs up can't leave it unsettled.
/// The receiver gets everything that happens. Dropping it cancels the request.
pub fn run(
    state: Arc<Gateway>,
    visitor: Visitor,
    mut work: Work,
    relays: bool,
    stop: Option<oneshot::Receiver<()>>,
) -> mpsc::Receiver<Out> {
    let (out, receiver) = mpsc::channel(32);
    tokio::spawn(async move {
        let gone = out.clone();
        let stopped = async {
            match stop {
                // An error means that nobody can cancel it any more, which isn't a cancellation.
                Some(stop) => {
                    if stop.await.is_err() {
                        std::future::pending::<()>().await;
                    }
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            answer = perform(&state, &visitor, &mut work, relays, &out) => {
                let _ = out.send(Out::Done(answer)).await;
            }
            () = gone.closed() => {}
            () = stopped => {}
        }
    });
    receiver
}

async fn perform(
    state: &Arc<Gateway>,
    visitor: &Visitor,
    work: &mut Work,
    relays: bool,
    out: &mpsc::Sender<Out>,
) -> Answer {
    let guard = guard(state, visitor, work).await?;
    let work = &*work;
    let tool = work.params["name"]
        .as_str()
        .filter(|_| work.method == "tools/call");
    let mut bill = match tool {
        Some(tool) => Some(reserve(state, visitor, work, tool, guard.as_ref()).await?),
        // Reading what a server offers is free.
        None => None,
    };
    let mut result = reach(state, visitor, work, guard.as_ref(), relays, out).await;
    let mut stopped = None;
    if let Some(guard) = &guard {
        stopped = check(guard, &mut result).await.err();
        if let (Some(bill), Some(notes)) = (&bill, guard.notes()) {
            bill.ledger.note_guardrails(&bill.id, &notes);
            bill.follow.guarded(Some(&notes));
        }
    }
    if let Some(stop) = stopped {
        if let Some(bill) = &mut bill {
            // It costs what it would have cost without the guardrail.
            let cost = match &result {
                Ok(Ok(_)) | Err(Failure::TimedOut(_)) => bill.price,
                Ok(Err(_)) | Err(_) => 0,
            };
            bill.follow.status(200);
            bill.settle("guardrail_blocked", cost);
        }
        return Err(RpcError::new(wire::REFUSED, stop.message));
    }
    let Some(bill) = &mut bill else {
        return result.unwrap_or_else(|failure| Err(explain(work, failure, None)));
    };
    match result {
        Ok(answer) => {
            let (outcome, cost) = match &answer {
                Ok(result) if result["resultType"] == "input_required" => ("input_required", 0),
                Ok(result) if result["isError"] == true => ("tool_error", bill.price),
                Ok(_) => ("completed", bill.price),
                Err(_) => ("tool_refused", 0),
            };
            bill.follow.status(200);
            if let Ok(result) = &answer {
                let result = json!({"type":"function_call_output","output":result["content"]});
                bill.follow
                    .answered(|transcript| transcript.read(&json!({"output":[result]})));
            }
            bill.settle(outcome, cost);
            answer
        }
        Err(failure) => {
            let (outcome, cost) = match failure {
                Failure::SignIn(_) => ("sign_in_required", 0),
                Failure::Unreachable(_) => ("unreachable", 0),
                // It may still be at work.
                Failure::TimedOut(_) => ("interrupted_estimate", bill.price),
            };
            bill.settle(outcome, cost);
            let link = match (&failure, work.server.has_user_sign_in()) {
                (Failure::SignIn(_), true) => {
                    super::pages::invite(state, &visitor.headers, &work.name, &visitor.owner())
                        .await
                        .ok()
                }
                _ => None,
            };
            Err(explain(work, failure, link))
        }
    }
}

/// Models read this, so it says what to do next.
fn explain(work: &Work, failure: Failure, link: Option<String>) -> RpcError {
    let name = &work.name;
    match (failure, link) {
        (Failure::SignIn(_), Some(link)) => {
            let mut error = RpcError::new(
                wire::REFUSED,
                format!(
                    "Someone has to sign in to {name} first. Ask the user to open this link, and \
                     then try again: {link}"
                ),
            );
            error.data = Some(json!({"sign_in_url":link}));
            error
        }
        (failure, _) => RpcError::new(
            wire::INTERNAL,
            format!("The MCP server {name} can't be used: {failure}."),
        ),
    }
}

fn served_as(work: &Work, tool: &str) -> String {
    format!("{}/{tool}", work.name).chars().take(200).collect()
}

/// Everything that a rule can call a tool: as in `allowed_mcp`, as its server does, and as
/// clients do.
pub fn names(server: &str, tool: &str) -> [String; 3] {
    [
        format!("{server}/{tool}"),
        tool.to_owned(),
        format!("{server}{SEPARATOR}{tool}"),
    ]
}

/// Checks what came back, whatever it is.
async fn check(guard: &Guard, result: &mut Result<Answer, Failure>) -> Result<(), Stop> {
    match result {
        Ok(Ok(answer)) => {
            guard.mcp_result(answer).await?;
            // Suggestions, and what the server wants to know first.
            for part in ["completion", "inputRequests"] {
                if let Some(part) = answer.get_mut(part) {
                    guard.mcp_message(part, true).await?;
                }
            }
            Ok(())
        }
        Ok(Err(error)) => check_error(guard, error, true).await,
        Err(Failure::SignIn(text) | Failure::Unreachable(text)) => {
            let mut said = Value::from(std::mem::take(text));
            let checked = guard.mcp_message(&mut said, true).await;
            said.as_str().unwrap_or_default().clone_into(text);
            checked
        }
        Err(Failure::TimedOut(_)) => Ok(()),
    }
}

async fn check_error(guard: &Guard, error: &mut RpcError, from_server: bool) -> Result<(), Stop> {
    let mut said = json!({"message":error.message,"data":error.data});
    guard.mcp_message(&mut said, from_server).await?;
    said["message"]
        .as_str()
        .unwrap_or_default()
        .clone_into(&mut error.message);
    error.data = error.data.take().map(|_| said["data"].take());
    Ok(())
}

/// The parts of a request other than a tool's arguments that someone may have written.
const WRITTEN: [&str; 5] = [
    "/uri",
    "/ref/uri",
    "/argument/value",
    "/context/arguments",
    "/inputResponses",
];

async fn check_request(guard: &Guard, names: Option<&[&str]>, work: &mut Work) -> Result<(), Stop> {
    let mut nothing = Value::Null;
    let arguments = match work.params.get_mut("arguments") {
        Some(arguments) => arguments,
        None => &mut nothing,
    };
    match names {
        Some(names) => guard.mcp_call(names, arguments).await?,
        None => guard.mcp_arguments(arguments).await?,
    }
    for place in WRITTEN {
        if let Some(part) = work.params.pointer_mut(place) {
            guard.mcp_message(part, false).await?;
        }
    }
    Ok(())
}

/// Checks a request before the server gets it. The answer needs the same guardrails.
async fn guard(
    state: &Gateway,
    visitor: &Visitor,
    work: &mut Work,
) -> Result<Option<Arc<Guard>>, RpcError> {
    let live = state.live();
    let tool = work.params["name"]
        .as_str()
        .filter(|_| work.method == "tools/call")
        .map(str::to_owned);
    let model = tool.as_ref().map(|tool| served_as(work, tool));
    let mut nothing = Value::Null;
    let chosen = guard_for(
        state,
        &live,
        &visitor.caller,
        &visitor.headers,
        model.clone().unwrap_or_default(),
        &mut nothing,
    );
    let (stop, guard) = match chosen {
        Ok(None) => return Ok(None),
        Ok(Some(guard)) => {
            let names = tool.map(|tool| names(&work.name, &tool));
            let names = names
                .as_ref()
                .map(|names| names.each_ref().map(|name| &**name));
            match check_request(&guard, names.as_ref().map(|names| &names[..]), work).await {
                Ok(()) => return Ok(Some(guard)),
                Err(stop) => (stop, Some(guard)),
            }
        }
        Err(stop) => (stop, None),
    };
    if let Some(model) = model {
        let watch = Watch::open(state.observer.as_ref(), Api::Tool, &visitor.headers);
        watch.caller(&visitor.caller);
        watch.answered(StatusCode::OK);
        let served = Served {
            advice: "",
            provider: TOOLS,
            model: model.clone(),
        };
        let selection = Some((work.name.as_str(), Some(served)));
        let notes = guard.and_then(|guard| guard.notes());
        watch.guarded(notes.as_ref());
        if let Ok(id) = state.ledger.reject(&visitor.caller, stop.code, selection) {
            if let Some(notes) = notes {
                state.ledger.note_guardrails(&id, &notes);
            }
            watch.refused(stop.code, &id, Some(&model));
        }
    }
    Err(RpcError::new(wire::REFUSED, stop.message))
}

async fn reserve(
    state: &Gateway,
    visitor: &Visitor,
    work: &Work,
    tool: &str,
    guard: Option<&Arc<Guard>>,
) -> Result<Bill, RpcError> {
    let price = work.server.price(tool);
    let model = served_as(work, tool);
    let notes = guard.and_then(|guard| guard.notes());
    let watch = Watch::open(state.observer.as_ref(), Api::Tool, &visitor.headers);
    watch.caller(&visitor.caller);
    watch.answered(StatusCode::OK);
    watch.request(&json!({"input":[{"type":"function_call","name":tool,
        "arguments":work.params["arguments"]}]}));
    let claim = Claim {
        retry_of: None,
        alias: work.name.clone(),
        served: Served {
            advice: "",
            provider: TOOLS,
            model: model.clone(),
        },
        reserve: price,
        record_shortfall: true,
        least: None,
    };
    match admit(&state.ledger, &visitor.caller, claim).await {
        Ok(Admission::Accepted(grant)) => {
            let follow = watch.tool(&grant.id, &work.name, &model, price);
            if let Some(notes) = &notes {
                state.ledger.note_guardrails(&grant.id, notes);
                follow.guarded(Some(notes));
            }
            Ok(Bill {
                ledger: state.ledger.clone(),
                follow,
                id: grant.id,
                price,
                paid: false,
                spent: visitor.spent.clone(),
            })
        }
        Ok(Admission::RateLimited(id, message)) => {
            watch.refused("rate_limited", &id, Some(&model));
            let mut error = RpcError::new(
                wire::REFUSED,
                format!("{message} Wait a minute before the next call."),
            );
            error.data = Some(json!({"reason":"rate_limited","retry_after_seconds":60}));
            Err(error)
        }
        Ok(Admission::Held(id, message)) => {
            watch.refused("over_budget", &id, Some(&model));
            Err(RpcError::new(wire::REFUSED, message))
        }
        Ok(Admission::OverBudget(id, message, budget)) => {
            watch.refused("over_budget", &id, Some(&model));
            watch.over_budget(budget);
            Err(RpcError::new(wire::REFUSED, message))
        }
        Ok(Admission::Blocked(id, message)) => {
            watch.refused("blocked", &id, Some(&model));
            Err(RpcError::new(wire::REFUSED, message))
        }
        Ok(Admission::Stopped(id, message)) => {
            watch.refused("chain_limit", &id, Some(&model));
            Err(RpcError::new(wire::REFUSED, message))
        }
        Ok(Admission::Revoked) => Err(RpcError::new(
            wire::REFUSED,
            "This RelayOrb key doesn't work any more.",
        )),
        Err(_) => Err(RpcError::new(
            wire::INTERNAL,
            "RelayOrb could not complete a local accounting operation.",
        )),
    }
}

async fn reach(
    state: &Arc<Gateway>,
    visitor: &Visitor,
    work: &Work,
    guard: Option<&Arc<Guard>>,
    relays: bool,
    out: &mpsc::Sender<Out>,
) -> Result<Answer, Failure> {
    let hub = &state.mcp;
    let connect = || hub.link(&state.ledger, &work.name, &work.server, visitor);
    let link = connect().await?;
    match ask(&link, work, guard, relays, out).await {
        // The server said that it doesn't know the session, so it hasn't begun.
        Err(_) if !link.is_open() && link.forgot() => {
            let link = connect().await?;
            ask(&link, work, guard, relays, out).await
        }
        answer => answer,
    }
}

async fn ask(
    link: &Link,
    work: &Work,
    guard: Option<&Arc<Guard>>,
    relays: bool,
    out: &mpsc::Sender<Out>,
) -> Result<Answer, Failure> {
    let (events, mut heard) = mpsc::channel(32);
    let mirrored = if link.is_modern() {
        // Guardrails have changed the arguments by now, and headers must not say more than those.
        let arguments = &work.params["arguments"];
        let shown = work.mirrored.iter().filter_map(|(name, path)| {
            let value = wire::mirrored_value(arguments, path)?;
            Some((name.clone(), wire::encode_header(&value)?))
        });
        shown.collect()
    } else {
        Vec::new()
    };
    let asked = link.ask(&work.method, work.params.clone(), mirrored, &events, relays);
    let mut asked = std::pin::pin!(asked);
    loop {
        tokio::select! {
            // What the server said before its answer comes before it.
            biased;
            Some(event) = heard.recv() => pass(event, guard, out).await,
            answer = &mut asked => {
                while let Ok(event) = heard.try_recv() {
                    pass(event, guard, out).await;
                }
                return answer;
            }
        }
    }
}

async fn pass(event: FromServer, guard: Option<&Arc<Guard>>, out: &mpsc::Sender<Out>) {
    let event = match (event, guard) {
        (FromServer::Note(note), None) => Out::Note(note),
        (FromServer::Note(mut note), Some(guard)) => {
            if let Some(params) = note.get_mut("params") {
                // The call goes on without it.
                if guard.mcp_message(params, true).await.is_err() {
                    return;
                }
            }
            Out::Note(note)
        }
        (FromServer::Ask(question, reply), None) => Out::Ask(question, reply),
        (FromServer::Ask(mut question, reply), Some(guard)) => {
            if let Some(params) = question.get_mut("params") {
                if let Err(stop) = guard.mcp_message(params, true).await {
                    let _ = reply.send(Err(RpcError::new(wire::REFUSED, stop.message)));
                    return;
                }
            }
            Out::Ask(question, checked_reply(guard.clone(), reply))
        }
    };
    // A client that doesn't read must not stop the server's work for long.
    let _ = tokio::time::timeout(Duration::from_secs(30), out.send(event)).await;
}

/// Checks what a client answers before the server gets it.
fn checked_reply(guard: Arc<Guard>, reply: oneshot::Sender<Answer>) -> oneshot::Sender<Answer> {
    let (send, answered) = oneshot::channel::<Answer>();
    tokio::spawn(async move {
        // Without an answer, the server hears that there is none.
        let Ok(mut answer) = answered.await else {
            return;
        };
        let checked = match &mut answer {
            Ok(value) => guard.mcp_message(value, false).await,
            Err(error) => check_error(&guard, error, false).await,
        };
        let answer = match checked {
            Ok(()) => answer,
            Err(stop) => Err(RpcError::new(wire::REFUSED, stop.message)),
        };
        let _ = reply.send(answer);
    });
    send
}
