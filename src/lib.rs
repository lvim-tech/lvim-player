//! lvim-player: audio (and, next, video) in a terminal, for the previews of the lvim tools — lvc first.
//!
//! [`Player::open`] starts playing a file and returns at once; the controls are cheap calls, [`Player::state`] is
//! a snapshot for a status line, and dropping the player stops the sound. Decoding is Symphonia's where it can be
//! and ffmpeg's (a process) where it cannot; the output is the default sound device through cpal, or a silent
//! one at the pace of a device for tests.
//!
//! The speed probe that decided how the video part is built is `src/bin/probe.rs`; the plan is
//! lua/.claude/plan/2026-12-19/lvim-player.md.

pub mod fullscreen;
mod output;
mod player;
pub mod resample;
pub mod serve;
pub mod source;
pub mod video;
pub mod view;

pub use output::Output;
pub use player::{Options, Player, State, VideoOptions};
pub use video::Frame;
