//! Session-owned agent coordination and the executable's bounded terminal view.

pub mod agents;
pub mod auth;
pub mod catalogue;
pub mod chat;
pub mod chatgpt;
pub mod config;
pub mod mcp;
pub mod persistence;
pub mod session;
pub mod theme;
pub mod update;
pub mod usage;
pub mod web_search;
pub mod workspace;
pub mod worktree;

mod agent_factory;
mod brand;
mod context;
mod files;
mod history;
mod output;
mod selection;
