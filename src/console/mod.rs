//! The shared gamepad shell (`pf-console-ui`) hosted on this client's SDL window.
//!
//! [`gl`] owns the GL context and the Skia surface; `pf_console_app::service` answers what the
//! shell asks the binary to do. The frame loop that joins them is `runtime::console_flow`.
//!
//! It reads and writes the ONE settings document (`services::store`) through the app's own
//! writer — see `services::store::console`.

mod gl;

pub(crate) use gl::{ConsoleGl, GPU_CACHE_BYTES};
