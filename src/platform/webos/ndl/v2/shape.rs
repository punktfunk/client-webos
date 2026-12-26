//! What LG's player needs in a picture to show it without delay.
//!
//! HEVC: the decoder starts on a picture when the next one begins, which is one frame later. An
//! access unit delimiter is that beginning, so every picture ends with one.
//!
//! AV1 needs none: its units carry their length, and a delimiter after one changes nothing.

use super::super::NdlCodec;

/// An HEVC access unit delimiter for any slice type, start code first.
const HEVC_DELIMITER: [u8; 7] = [0, 0, 0, 1, 0x46, 0x01, 0x50];

/// `au` as the player gets it. `out` holds it where it differs from what came in.
pub(super) fn shape<'a>(codec: NdlCodec, au: &'a [u8], out: &'a mut Vec<u8>) -> &'a [u8] {
    match codec {
        NdlCodec::H265 => {
            out.clear();
            out.extend_from_slice(without_delimiter(au));
            out.extend_from_slice(&HEVC_DELIMITER);
            &out[..]
        }
        _ => au,
    }
}

/// `au` past a delimiter of its own: the player never gets two in a row.
fn without_delimiter(au: &[u8]) -> &[u8] {
    let code = match au {
        [0, 0, 1, ..] => 3,
        [0, 0, 0, 1, ..] => 4,
        _ => return au,
    };
    if au.get(code).map(|head| head >> 1 & 0x3f) != Some(35) {
        return au;
    }
    // The next start code, with the zero byte that may lead it.
    match au[code..].windows(3).position(|w| w == [0, 0, 1]) {
        Some(at) if au[code + at - 1] == 0 => &au[code + at - 1..],
        Some(at) => &au[code + at..],
        None => au,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_hevc_picture_ends_with_a_delimiter() {
        let au = [0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x33];
        let mut out = Vec::new();
        let fed = shape(NdlCodec::H265, &au, &mut out);
        assert_eq!(fed, [&au[..], &HEVC_DELIMITER[..]].concat());
    }

    #[test]
    fn a_delimiter_ahead_of_the_picture_goes() {
        let picture = [0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x33];
        for code in [&[0, 0, 0, 1][..], &[0, 0, 1][..]] {
            let au = [code, &[0x46, 0x01, 0x50], &picture].concat();
            let mut out = Vec::new();
            let fed = shape(NdlCodec::H265, &au, &mut out);
            assert_eq!(fed, [&picture[..], &HEVC_DELIMITER[..]].concat());
        }
    }

    #[test]
    fn other_codecs_pass_unchanged() {
        let au = [0x12, 0x00, 0x32, 0x02, 0xbf, 0xcb];
        let mut out = Vec::new();
        assert_eq!(shape(NdlCodec::Av1, &au, &mut out), au);
        assert_eq!(shape(NdlCodec::H264, &au, &mut out), au);
    }
}
