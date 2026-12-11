//! Connects to a punktfunk host and drives the video/audio hardware pipelines.
//!
//! Video runs on a dedicated thread (`pump`'s video pump), which pulls access units off the
//! transport and hands them to `stage`'s `VideoStage` — PTS anchoring, freeze-until-reanchor and
//! backlog metering, all of it written against `core::media`'s `VideoSink` rather than against
//! any one backend.
//!
//! Audio takes one of two routes (`core::model::AudioRoutePref`) and always on a thread of its
//! own: `audio`'s stage decodes (or forwards) into whichever `AudioSink` the route selected — the
//! SDL device, or NDL's Opus plane. Neither shares the main loop, which draws the UI and the
//! stream overlays (Skia on a GL context).
//!
//! The module is split by phase: `connect` runs the handshake, `pipeline` builds the decode path
//! it settled on, and `pump` keeps it fed. The pumps, `stage`, `timeline`, the overlay's
//! counters (`StreamStats`) and the speed test (`probe`) are `pf_console_app`'s; `poc_bridge` is
//! what NDL needs fed ahead of an HEVC anchor. The bounded teardown join is `services::join`.
//!
//! Nothing here touches SDL: the pad-feedback drain, which does, lives with the loop that owns
//! the SDL objects (`runtime::session_ext`).
pub mod audio;
mod connect;
pub mod pad_audio;
mod pipeline;
mod poc_bridge;

pub use connect::{connect, ConnectAttempt, ConnectParams, Connected};
pub use pf_console_app::session::pump::spawn_audio_feed;
pub use pf_console_app::session::{probe, StreamStats};
use pf_console_app::session::{pump, stage, timeline};
