//! The watcher: a timer outside the model calls `pm watch tick` for an open campaign.
//!
//! A tick gathers one [`snapshot`] from files and processes, [`verdict::decide`] turns it
//! into a verdict, a new watch state and a list of actions, and [`apply`] performs the
//! actions. `decide` and the message builders read nothing but their arguments, so the
//! same snapshot gives the same verdict in every edition.
//!
//! A tick never runs a check, opens a campaign or adds a goal or a cell. Progress is a
//! changed artifact or an executor record of real work; process liveness, log growth and
//! what an agent says are not progress.

pub mod action;
pub mod apply;
pub mod artifacts;
pub mod commands;
pub mod hooks;
pub mod host;
pub mod ladder;
pub mod live;
pub mod message;
pub mod notice;
pub mod report;
pub mod session;
pub mod snapshot;
pub mod state;
pub mod subagents;
pub mod tick;
pub mod units;
pub mod verdict;
pub mod worker;

#[cfg(test)]
mod testkit;
#[cfg(test)]
mod tests;

/// The harnesses a chat session can be bound with.
pub const HARNESSES: [&str; 3] = ["codex", "claude", "agy"];
/// Marks every message of the watcher, so that it is not taken for a person's input.
pub const MARK: &str = "progress-monitor 점검";
