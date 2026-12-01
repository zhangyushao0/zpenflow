//! Codec levels: what a stream needs, and what an encoder declared.
//!
//! A level caps the decoder's workload: picture size and luma samples per
//! second. A decoder may refuse a stream whose SPS declares a level it
//! doesn't support, and a stream that *exceeds* its declared level is
//! non-conformant. Tablet panels at high refresh rates sit near the top of
//! the 5.x levels: 2880×1800 at 120 fps needs H.264 level 6.0 and HEVC
//! level 5.2.
//!
//! Levels are returned as the bitstream's `level_idc`: H.264 uses
//! level × 10 (5.2 → 52), HEVC uses level × 30 (5.2 → 156).

use super::Codec;

/// H.264 Table A-1: (level_idc, MaxMBPS, MaxFS), ascending.
const H264_LEVELS: &[(u8, u64, u64)] = &[
    (30, 40_500, 1_620),
    (31, 108_000, 3_600),
    (32, 216_000, 5_120),
    (40, 245_760, 8_192),
    (41, 245_760, 8_192),
    (42, 522_240, 8_704),
    (50, 589_824, 22_080),
    (51, 983_040, 36_864),
    (52, 2_073_600, 36_864),
    (60, 4_177_920, 139_264),
    (61, 8_355_840, 139_264),
    (62, 16_711_680, 139_264),
];

/// HEVC Table A.8 (Main tier): (general_level_idc, MaxLumaPs, MaxLumaSr),
/// ascending.
const HEVC_LEVELS: &[(u8, u64, u64)] = &[
    (90, 552_960, 16_588_800),
    (93, 983_040, 33_177_600),
    (120, 2_228_224, 66_846_720),
    (123, 2_228_224, 133_693_440),
    (150, 8_912_896, 267_386_880),
    (153, 8_912_896, 534_773_760),
    (156, 8_912_896, 1_069_547_520),
    (180, 35_651_584, 1_069_547_520),
    (183, 35_651_584, 2_139_095_040),
    (186, 35_651_584, 4_278_190_080),
];

/// The lowest level whose limits cover `width`×`height` at `fps`, or
/// `None` if no level does.
pub fn required_level(codec: Codec, width: u32, height: u32, fps: u32) -> Option<u8> {
    let (w, h, fps) = (width as u64, height as u64, fps as u64);
    match codec {
        Codec::H264 => {
            let mbs = w.div_ceil(16) * h.div_ceil(16);
            H264_LEVELS
                .iter()
                .find(|&&(_, max_mbps, max_fs)| mbs <= max_fs && mbs * fps <= max_mbps)
                .map(|&(idc, _, _)| idc)
        }
        Codec::Hevc => {
            let ps = w * h;
            HEVC_LEVELS
                .iter()
                .find(|&&(_, max_ps, max_sr)| ps <= max_ps && ps * fps <= max_sr)
                .map(|&(idc, _, _)| idc)
        }
    }
}

/// `level_idc` → "5.2"-style text.
pub fn level_name(codec: Codec, idc: u8) -> String {
    let tenths = match codec {
        Codec::H264 => idc as u32,
        Codec::Hevc => idc as u32 / 3,
    };
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// The level declared by the first SPS in an Annex-B bitstream.
pub fn declared_level(codec: Codec, annex_b: &[u8]) -> Option<u8> {
    for nal in nal_units(annex_b) {
        match codec {
            Codec::H264 if nal.first().map(|b| b & 0x1F) == Some(7) => {
                // nal header, profile_idc, constraint flags, level_idc
                return rbsp(nal, 4).get(3).copied();
            }
            Codec::Hevc if nal.first().map(|b| (b >> 1) & 0x3F) == Some(33) => {
                // 2-byte nal header, vps id / max sub layers / nesting,
                // profile space/tier/idc, 4 bytes compatibility flags,
                // 6 bytes constraint flags, general_level_idc.
                return rbsp(nal, 15).get(14).copied();
            }
            _ => {}
        }
    }
    None
}

/// NAL units of an Annex-B stream (start codes removed).
fn nal_units(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(k, &s)| {
            let mut end = starts.get(k + 1).map_or(data.len(), |&n| n - 3);
            // A 4-byte start code leaves its leading zero on the previous NAL.
            while end > s && data[end - 1] == 0 {
                end -= 1;
            }
            &data[s..end]
        })
        .collect()
}

/// The first `n` bytes of a NAL with emulation-prevention bytes removed.
fn rbsp(nal: &[u8], n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n);
    let mut zeros = 0;
    for &b in nal {
        if out.len() >= n {
            break;
        }
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tablet_modes_need_the_top_5x_levels_or_more() {
        // 2880×1800 = MovinkPad Pro 14; 2560×1600 = a common 16:10 panel.
        assert_eq!(required_level(Codec::H264, 2880, 1800, 120), Some(60));
        assert_eq!(required_level(Codec::H264, 2880, 1800, 60), Some(52));
        assert_eq!(required_level(Codec::H264, 1920, 1080, 60), Some(42));
        assert_eq!(required_level(Codec::Hevc, 2880, 1800, 120), Some(156));
        assert_eq!(required_level(Codec::Hevc, 2880, 1800, 60), Some(153));
        assert_eq!(required_level(Codec::Hevc, 1920, 1080, 60), Some(123));
        assert_eq!(level_name(Codec::Hevc, 156), "5.2");
        assert_eq!(level_name(Codec::H264, 60), "6.0");
    }

    #[test]
    fn reads_h264_level_from_sps() {
        // AUD, then SPS: profile 66 (baseline), flags 0xC0, level 5.2.
        let stream = [
            0, 0, 0, 1, 0x09, 0xF0, 0, 0, 0, 1, 0x67, 66, 0xC0, 52, 0xAB, 0xCD,
        ];
        assert_eq!(declared_level(Codec::H264, &stream), Some(52));
    }

    #[test]
    fn reads_hevc_level_through_emulation_prevention() {
        // SPS (type 33): header 0x42 0x01, then vps/sublayers byte,
        // profile byte, compatibility flags 0x60 0 0 0, then six bytes of
        // constraint flags that start 0x90 and are otherwise zero. The
        // zero run gets emulation-prevention bytes, which must be skipped
        // to find general_level_idc = 156 (5.2).
        let stream = [
            0, 0, 0, 1, 0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
            0x03, 0x00, 0x00, 0x00, 156, 0xFF,
        ];
        assert_eq!(declared_level(Codec::Hevc, &stream), Some(156));
    }

    #[test]
    fn no_sps_no_level() {
        assert_eq!(declared_level(Codec::H264, &[0, 0, 1, 0x65, 1, 2, 3]), None);
    }
}
