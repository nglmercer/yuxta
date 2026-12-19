//! Just enough H.264 to name the stream for the browser.

/// The WebCodecs codec string (`avc1.PPCCLL`) from the first sequence
/// parameter set in an Annex B access unit.
pub fn codec_string(annex_b: &[u8]) -> Option<String> {
    let mut i = 0;
    while i + 3 < annex_b.len() {
        let start = if annex_b[i..].starts_with(&[0, 0, 1]) {
            3
        } else if annex_b[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else {
            i += 1;
            continue;
        };
        let nal = annex_b.get(i + start..)?;
        if nal.first()? & 0x1f == 7 {
            let [profile, constraints, level] = [*nal.get(1)?, *nal.get(2)?, *nal.get(3)?];
            return Some(format!("avc1.{profile:02x}{constraints:02x}{level:02x}"));
        }
        i += start;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codec_comes_from_the_sps() {
        let au = [0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x33, 0xaa, 0, 0, 1, 0x68, 0xce];
        assert_eq!(codec_string(&au).as_deref(), Some("avc1.4d4033"));
        assert_eq!(codec_string(&[0, 0, 1, 0x41, 0x9a]), None, "no SPS in a delta frame");
        assert_eq!(codec_string(&[0, 0, 1, 0x67]), None, "truncated");
    }
}
