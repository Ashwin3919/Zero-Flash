//! flash: a Rust port of the Freehand agent harness.
//! One loop, one bash tool, and a transcript file the model can edit to manage its own context.
//!
//! Layers, top to bottom (each only calls the ones below it):
//!
//! - front ends: `repl` (chat), `acp`, `web`, and the `-p` / `sub` commands in the binary and `subagent`
//! - `app`: open a session, submit a message; shared by every front end
//! - `agent`: the turn loop, retries, accounting, compaction driver, permission gate
//! - blocks: `provider` (model APIs), `tool` + `permissions` + `sandbox` + `hooks` (running bash),
//!   `session` + `snapshots` + `trace` (files on disk), `compaction`, `context`, `meter`, `config`
//! - terminal: `ui`, `tui`, `render`, `keys`

pub mod acp;
pub mod agent;
pub mod app;
pub mod commands;
pub mod compaction;
pub mod config;
pub mod context;
pub mod hooks;
pub mod judge;
pub mod keys;
pub mod mcp;
pub mod meter;
pub mod permissions;
pub mod prompts;
pub mod provider;
pub mod render;
pub mod report;
pub mod repl;
pub mod retry;
pub mod sandbox;
pub mod selfconfig;
pub mod session;
pub mod setup;
pub mod snapshots;
pub mod subagent;
pub mod tool;
pub mod trace;
pub mod tui;
pub mod ui;
pub mod web;
pub mod websettings;
