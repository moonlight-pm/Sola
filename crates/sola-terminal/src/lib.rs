//! Terminal engine: alacritty grid, PTY + tmux, iced canvas view.
//!
//! The `sola-terminal` binary is the untitled-shell app. Other kit apps
//! (notably `sola-projects`) reuse this crate as a library. Call
//! [`tmux::configure`] before any PTY if you must not share socket `sola`.

pub mod desk;
pub mod emulator;
pub mod extkeys;
pub mod history;
pub mod input;
pub mod links;
pub mod osc9999;
pub mod perf;
pub mod pty;
pub mod remote;
pub mod sel_follow;
pub mod sessions;
pub mod state;
pub mod term_view;
pub mod tmux;
