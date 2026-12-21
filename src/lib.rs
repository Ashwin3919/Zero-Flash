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

/// Give memory freed since the last call back to the system. The allocator keeps freed memory for reuse, so after
/// one big command output or request the process stayed that big; called between steps, it shrinks back.
pub fn give_back_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: libc::size_t) -> libc::size_t;
        }
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

/// Fewer allocator arenas: each thread that allocates would otherwise get its own, each keeping its own free memory.
pub fn lean_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}
