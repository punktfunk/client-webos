//! The media vocabulary the consoles share (`pf_console_app::core::media`), plus the one load
//! failure only a TV has.
pub use pf_console_app::core::media::*;

/// Load refused: the TV's app sandbox hides the decoder's device from this app. The TV's owner
/// can fix that, so `core::errors::connect_notice` gives it its own sentence.
#[derive(Debug)]
pub struct DecoderBlocked {
    /// SoC/board codename, for the log.
    pub machine: String,
}

impl std::fmt::Display for DecoderBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this TV's jailer config leaves /dev/rtkmem unreadable (machine {})",
            self.machine
        )
    }
}

impl std::error::Error for DecoderBlocked {}
