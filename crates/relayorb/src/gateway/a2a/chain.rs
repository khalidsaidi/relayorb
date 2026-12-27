//! Which calls led to a request. An agent that calls models, tools and other agents does so with a
//! pass, and everything done with it belongs to the chain that the first caller began.

use anyhow::{ensure, Result};
use serde::{Deserialize, Serialize};

use crate::gateway::config::digest;

/// What the pass of an agent starts with.
pub const PASS_PREFIX: &str = "rp-";

/// A request's place in a chain.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub chain: String,
    /// The calls of agents on the way here, each with a `/` after it.
    pub path: String,
    /// The call of an agent that made this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// The agents on the way here. The last one is at work.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    /// Limits on parts of the chain that this request is in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fences: Vec<Fence>,
    /// The trace that all of its requests are in.
    pub trace: String,
}

/// A limit on what a part of a chain may cost, and on how many calls it may make.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Fence {
    pub chain: String,
    /// Everything whose path starts like this is inside.
    pub path: String,
    /// The agent whose call this is about. None for the whole chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most_micros: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub most_calls: Option<u32>,
}

impl Fence {
    pub fn holds(&self, link: &Link) -> bool {
        self.chain == link.chain && link.path.starts_with(&self.path)
    }

    pub fn owner(&self) -> String {
        match &self.agent {
            Some(agent) => format!("this call of agent {agent}"),
            None => "this chain of calls".to_owned(),
        }
    }

    pub fn subject(&self) -> String {
        match &self.agent {
            Some(agent) => format!("This call of agent {agent}"),
            None => "This chain of calls".to_owned(),
        }
    }
}

/// The trace ID of a chain that no other system has one for. A chain that began with a call of an
/// agent has that call's, as every request does.
pub fn trace_of(chain: &str) -> String {
    match uuid::Uuid::try_parse(chain) {
        Ok(id) => id.simple().to_string(),
        Err(_) => hex::encode(&digest(&format!("trace of {chain}"))[..16]),
    }
}

/// The span ID that stands for a request in what goes to OpenTelemetry.
pub fn span_of(request: &str) -> String {
    hex::encode(&digest(request)[..8])
}

impl Link {
    /// The place of what a client sends under a name of its own.
    pub fn named(key: &str, name: &str, trace: Option<String>, most_micros: Option<i64>) -> Self {
        let chain = format!("{key}:{name}");
        let fences = most_micros.map(|most| Fence {
            chain: chain.clone(),
            path: String::new(),
            agent: None,
            most_micros: Some(most),
            most_calls: None,
        });
        Self {
            trace: trace.unwrap_or_else(|| trace_of(&chain)),
            fences: fences.into_iter().collect(),
            chain,
            ..Self::default()
        }
    }

    /// The place of a call of an agent, whose request is `id`.
    pub fn enter(
        before: Option<&Self>,
        id: &str,
        agent: &str,
        most_micros: Option<i64>,
        most_calls: Option<u32>,
        trace: Option<String>,
    ) -> Self {
        let mut link = before.cloned().unwrap_or_else(|| Self {
            chain: id.to_owned(),
            trace: trace.unwrap_or_else(|| trace_of(id)),
            ..Self::default()
        });
        link.path += id;
        link.path.push('/');
        link.agents.push(agent.to_owned());
        if most_micros.is_some() || most_calls.is_some() {
            link.fences.push(Fence {
                chain: link.chain.clone(),
                path: link.path.clone(),
                agent: Some(agent.to_owned()),
                most_micros,
                most_calls,
            });
        }
        link
    }

    /// The place of whatever the agent does during that call.
    pub fn inside(&self, id: &str) -> Self {
        Self {
            parent: Some(id.to_owned()),
            ..self.clone()
        }
    }
}

/// Reads an amount such as `0.25` from a header, in millionths of a dollar.
pub fn dollars(text: &str) -> Result<i64> {
    let amount: f64 = text.trim().trim_start_matches('$').parse()?;
    ensure!(
        amount.is_finite() && amount > 0.0 && amount <= 1_000_000.0,
        "an amount has to be above zero"
    );
    // Down, because it's a limit.
    #[allow(clippy::cast_possible_truncation)]
    let micros = (amount * 1_000_000.0 + 1e-6).floor() as i64;
    ensure!(micros > 0, "an amount has to be above zero");
    Ok(micros)
}
