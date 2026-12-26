//! What LG's player needs in a picture to show it without delay.
//!
//! HEVC: the decoder starts on a picture when the next one begins, which is one frame later. An
//! access unit delimiter is that beginning, so every picture ends with one. AV1 needs none: its
//! units carry their length.
//!
//! AV1: the player takes the frame rate from the sequence header. A stream that names none plays
//! as 60 Hz, and the sink drops every picture past that rate. A header without a rate gets the
//! stream's.

use super::super::NdlCodec;

/// An HEVC access unit delimiter for any slice type, start code first.
const HEVC_DELIMITER: [u8; 7] = [0, 0, 0, 1, 0x46, 0x01, 0x50];

/// `au` as the player gets it. `out` holds it where it differs from what came in.
pub(super) fn shape<'a>(codec: NdlCodec, rate_mhz: u32, au: &'a [u8], out: &'a mut Vec<u8>) -> &'a [u8] {
    match codec {
        NdlCodec::H265 => {
            out.clear();
            out.extend_from_slice(without_delimiter(au));
            out.extend_from_slice(&HEVC_DELIMITER);
            &out[..]
        }
        NdlCodec::Av1 if rate_mhz > 0 && av1_with_rate(au, rate_mhz, out) => &out[..],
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

/// Writes `unit` to `out` with `rate_mhz` in its sequence header. False where the unit has no
/// such header or one this leaves alone: with a rate, of a still picture, or without a length.
fn av1_with_rate(unit: &[u8], rate_mhz: u32, out: &mut Vec<u8>) -> bool {
    let mut at = 0;
    while let Some(&head) = unit.get(at) {
        if head & 2 == 0 {
            return false;
        }
        let size_at = at + 1 + usize::from(head & 4 != 0);
        let Some((size, used)) = unit.get(size_at..).and_then(leb128) else {
            return false;
        };
        let (body, end) = (size_at + used, size_at + used + size);
        if end > unit.len() {
            return false;
        }
        match head >> 3 & 0xf {
            // The sequence header.
            1 => {
                let Some(header) = with_timing(&unit[body..end], rate_mhz) else {
                    return false;
                };
                out.clear();
                out.extend_from_slice(&unit[..size_at]);
                put_leb128(out, header.len());
                out.extend_from_slice(&header);
                out.extend_from_slice(&unit[end..]);
                return true;
            }
            // A temporal delimiter, metadata or padding: the header may follow.
            2 | 5 | 15 => at = end,
            _ => return false,
        }
    }
    false
}

/// The sequence header `header` with a fixed rate of `rate_mhz`, or `None` where it has timing
/// or is the short form of a still picture.
fn with_timing(header: &[u8], rate_mhz: u32) -> Option<Vec<u8>> {
    // seq_profile in three bits, still_picture, reduced_still_picture_header,
    // timing_info_present_flag.
    if header.first()? & 0b1100 != 0 {
        return None;
    }
    // The header ends in a one bit and zeros to the byte.
    let last = header.iter().rposition(|b| *b != 0)?;
    let bits = last * 8 + 7 - header[last].trailing_zeros() as usize;
    if bits < 6 {
        return None;
    }
    let bit = |i: usize| header[i / 8] >> (7 - i % 8) & 1;
    let ticks = gcd(1000, rate_mhz);
    let mut out = Bits::default();
    (0..5).for_each(|i| out.put(bit(i)));
    out.put(1); // timing_info_present_flag
    out.word(1000 / ticks); // num_units_in_display_tick
    out.word(rate_mhz / ticks); // time_scale
    out.put(1); // equal_picture_interval
    out.put(1); // num_ticks_per_picture_minus_1 = 0
    out.put(0); // decoder_model_info_present_flag
    (6..bits).for_each(|i| out.put(bit(i)));
    out.put(1);
    Some(out.bytes)
}

#[derive(Default)]
struct Bits {
    bytes: Vec<u8>,
    used: usize,
}

impl Bits {
    fn put(&mut self, bit: u8) {
        if self.used % 8 == 0 {
            self.bytes.push(0);
        }
        *self.bytes.last_mut().expect("pushed above") |= bit << (7 - self.used % 8);
        self.used += 1;
    }

    fn word(&mut self, value: u32) {
        (0..32).rev().for_each(|i| self.put((value >> i & 1) as u8));
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// A LEB128 value and its length in bytes.
fn leb128(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut value = 0;
    for (i, byte) in bytes.iter().take(4).enumerate() {
        value |= usize::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

fn put_leb128(out: &mut Vec<u8>, mut value: usize) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A temporal delimiter, a sequence header that names no rate, and the start of a frame.
    const AV1_KEY: [u8; 20] = [
        0x12, 0x00, 0x0a, 0x0c, 0x02, 0x00, 0x00, 0x72, 0x57, 0x7d, 0xff, 0x0d, 0xe2, 0x57, 0xca, 0x02, 0x32, 0xbf,
        0xcb, 0x4b,
    ];
    /// The same after `ffmpeg -bsf:v av1_metadata=tick_rate=120:num_ticks_per_picture=1`.
    const AV1_KEY_120: [u8; 29] = [
        0x12, 0x00, 0x0a, 0x15, 0x04, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x01, 0xe3, 0x40, 0x00, 0x0e, 0x4a, 0xef,
        0xbf, 0xe1, 0xbc, 0x4a, 0xf9, 0x40, 0x40, 0x32, 0xbf, 0xcb, 0x4b,
    ];

    #[test]
    fn an_hevc_picture_ends_with_a_delimiter() {
        let au = [0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x33];
        let mut out = Vec::new();
        let fed = shape(NdlCodec::H265, 0, &au, &mut out);
        assert_eq!(fed, [&au[..], &HEVC_DELIMITER[..]].concat());
    }

    #[test]
    fn a_delimiter_ahead_of_the_picture_goes() {
        let picture = [0, 0, 0, 1, 0x02, 0x01, 0xd0, 0x33];
        for code in [&[0, 0, 0, 1][..], &[0, 0, 1][..]] {
            let au = [code, &[0x46, 0x01, 0x50], &picture].concat();
            let mut out = Vec::new();
            let fed = shape(NdlCodec::H265, 0, &au, &mut out);
            assert_eq!(fed, [&picture[..], &HEVC_DELIMITER[..]].concat());
        }
    }

    #[test]
    fn an_av1_header_gets_the_rate_as_ffmpeg_writes_it() {
        let mut out = Vec::new();
        assert_eq!(shape(NdlCodec::Av1, 120_000, &AV1_KEY, &mut out), AV1_KEY_120);
    }

    #[test]
    fn a_rate_that_is_no_whole_number_keeps_its_fraction() {
        let timed = with_timing(&AV1_KEY[4..16], 119_880).unwrap();
        let word = |at: usize| {
            (0..32).fold(0u32, |v, i| {
                v << 1 | u32::from(timed[(at + i) / 8] >> (7 - (at + i) % 8) & 1)
            })
        };
        assert_eq!((word(6), word(38)), (25, 2997));
    }

    #[test]
    fn av1_without_a_header_or_with_a_rate_passes_unchanged() {
        let mut out = Vec::new();
        let frame = [0x12, 0x00, 0x32, 0x02, 0xbf, 0xcb];
        assert_eq!(shape(NdlCodec::Av1, 120_000, &frame, &mut out), frame);
        assert_eq!(shape(NdlCodec::Av1, 120_000, &AV1_KEY_120, &mut out), AV1_KEY_120);
        assert_eq!(shape(NdlCodec::Av1, 0, &AV1_KEY, &mut out), AV1_KEY);
        assert_eq!(shape(NdlCodec::H264, 60_000, &AV1_KEY, &mut out), AV1_KEY);
    }
}
