//! One address for all agents that speak the A2A protocol: `/a2a/<agent>`. What an agent does
//! while it works for someone counts against that caller's budget.

mod account;
pub mod admin;
pub mod bridge;
mod calls;
mod card;
pub mod chain;
pub mod push;
mod serve;
pub mod settings;
pub mod store;
#[cfg(test)]
mod tests;
mod upstream;
pub mod wire;

pub use calls::{MAX_COST_HEADER, PASS_HEADER};
pub use serve::router;
pub use settings::Agent;
pub use upstream::Hub;
