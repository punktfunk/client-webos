//! The consoles' failure wording (`pf_console_app::core::errors`), plus the sentence for a
//! refusal this client raises itself: a decoder the TV's sandbox hides.
use punktfunk_core::PunktfunkError;

pub use pf_console_app::core::errors::*;

use crate::core::media::DecoderBlocked;

/// The menu's notice for a stream connect that failed. A blocked decoder and a `PunktfunkError`
/// say why after "Couldn't connect"; anything else reads as a stream that did not start. The
/// caller logs the chain.
pub fn connect_notice(err: &anyhow::Error) -> String {
    let fallback = pf_l10n::client::dial_stream_start_failed();
    if err.is::<DecoderBlocked>() {
        pf_l10n::client::dial_connect_failed(pf_l10n::console::console_webos_decoder_blocked())
    } else if err.is::<PunktfunkError>() {
        pf_l10n::client::dial_connect_failed(friendly(err, fallback))
    } else {
        fallback.into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blocked_decoder_names_its_fix_and_the_log_keeps_the_device() {
        let blocked = DecoderBlocked { machine: "k5lp".into() };
        let err = anyhow::Error::new(blocked).context("NDL v1 load");
        assert_eq!(
            connect_notice(&err),
            pf_l10n::client::dial_connect_failed(pf_l10n::console::console_webos_decoder_blocked())
        );
        assert!(format!("{err:#}").contains("/dev/rtkmem unreadable (machine k5lp)"));
    }
}
