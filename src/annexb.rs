//! H.264 as a hardware encoder writes it (AVCC, length-prefixed NAL units) rewritten as
//! Annex B, which is what x264 writes and viewers, recordings and the web client take.

/// Rewrites NAL units with `len_size`-byte big-endian length prefixes as Annex B (4-byte
/// start codes), appending to `out`. None if a length runs past the end.
pub fn from_avcc(mut data: &[u8], len_size: usize, out: &mut Vec<u8>) -> Option<()> {
    if !(1..=4).contains(&len_size) {
        return None;
    }
    while !data.is_empty() {
        let (head, rest) = data.split_at_checked(len_size)?;
        let n = head.iter().fold(0usize, |n, &b| n << 8 | b as usize);
        let (nal, rest) = rest.split_at_checked(n)?;
        push(nal, out);
        data = rest;
    }
    Some(())
}

/// Appends one NAL unit with its start code.
pub fn push(nal: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(nal);
}

/// A copy of the SPS `nal` that says frames are never reordered (VUI
/// `max_num_reorder_frames` 0), or None if it says so already, isn't an SPS or can't be
/// parsed. Without it, hardware decoders hold back as many frames as the level's picture
/// buffer has room for. Only for streams without B-frames.
pub fn without_reordering(nal: &[u8]) -> Option<Vec<u8>> {
    let (&header, payload) = nal.split_first()?;
    if header & 0x1f != 7 {
        return None;
    }
    let mut r = Bits::new(unescape(payload));
    let refs = skip_to_vui(&mut r)?;
    let mut w = Bits::default();
    let has_vui = r.flag()?;
    if has_vui {
        skip_to_restriction(&mut r)?;
        w.copy(&r, 0..r.pos);
    } else {
        w.copy(&r, 0..r.pos - 1);
        w.put(1, 1);
        // Nothing else in the VUI: its eight other presence flags, all off.
        w.put(8, 0);
    }
    if has_vui && r.flag()? {
        // Motion vectors over picture bounds, two size limits, two vector ranges.
        r.skip(1)?;
        r.skip_ue(4)?;
        w.copy(&r, w.len()..r.pos);
        if r.ue()? == 0 {
            return None;
        }
        w.put_ue(0);
        w.put_ue(r.ue()?);
    } else {
        // The flag and the same five, saying there's no limit, then the reordering and
        // buffer size.
        w.put(2, 0b11);
        for v in [0, 0, 15, 15, 0, refs] {
            w.put_ue(v);
        }
    }
    // Only the stop bit may be left, or this was misread.
    if !r.flag()? || r.bits[r.pos..].contains(&true) {
        return None;
    }
    w.put(1, 1);
    let mut out = vec![header];
    escape(&w.bytes(), &mut out);
    Some(out)
}

/// Reads an SPS up to `vui_parameters_present_flag` (H.264 7.3.2.1.1); returns
/// `max_num_ref_frames`.
fn skip_to_vui(r: &mut Bits) -> Option<u32> {
    let profile = r.u(8)?;
    r.skip(16)?; // constraint flags, level
    r.skip_ue(1)?;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        let chroma = r.ue()?;
        if chroma == 3 {
            r.skip(1)?;
        }
        r.skip_ue(2)?; // bit depths
        r.skip(1)?;
        if r.flag()? {
            for i in 0..if chroma == 3 { 12 } else { 8 } {
                if r.flag()? {
                    skip_scaling_list(r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.skip_ue(1)?; // frame_num size
    match r.ue()? {
        0 => r.skip_ue(1)?,
        1 => {
            r.skip(1)?;
            r.skip_ue(2)?;
            let n = r.ue()?;
            r.skip_ue(n)?;
        }
        2 => {}
        _ => return None,
    }
    let refs = r.ue().filter(|&n| n <= 16)?;
    r.skip(1)?;
    r.skip_ue(2)?; // width, height
    if !r.flag()? {
        r.skip(1)?;
    }
    r.skip(1)?;
    if r.flag()? {
        r.skip_ue(4)?; // cropping
    }
    Some(refs)
}

fn skip_scaling_list(r: &mut Bits, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i64, 8i64);
    for _ in 0..size {
        if next != 0 {
            let k = r.ue()? as i64;
            let delta = if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) };
            next = (last + delta).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// Reads a VUI up to `bitstream_restriction_flag` (H.264 E.1.1).
fn skip_to_restriction(r: &mut Bits) -> Option<()> {
    if r.flag()? && r.u(8)? == 255 {
        r.skip(32)?; // sample aspect ratio
    }
    if r.flag()? {
        r.skip(1)?; // overscan
    }
    if r.flag()? {
        r.skip(4)?;
        if r.flag()? {
            r.skip(24)?; // colours
        }
    }
    if r.flag()? {
        r.skip_ue(2)?; // chroma location
    }
    if r.flag()? {
        r.skip(65)?; // timing
    }
    let mut hrd = false;
    for _ in 0..2 {
        if r.flag()? {
            hrd = true;
            let n = r.ue().filter(|&n| n < 32)?;
            r.skip(8)?;
            for _ in 0..=n {
                r.skip_ue(2)?;
                r.skip(1)?;
            }
            r.skip(20)?;
        }
    }
    r.skip(if hrd { 2 } else { 1 })
}

/// Bits to read from `pos`, or to append to.
#[derive(Default)]
struct Bits {
    bits: Vec<bool>,
    pos: usize,
}

impl Bits {
    fn new(bytes: Vec<u8>) -> Self {
        let bit = |b: u8| (0..8).rev().map(move |i| b >> i & 1 == 1);
        Bits {
            bits: bytes.into_iter().flat_map(bit).collect(),
            pos: 0,
        }
    }

    fn flag(&mut self) -> Option<bool> {
        let bit = *self.bits.get(self.pos)?;
        self.pos += 1;
        Some(bit)
    }

    fn u(&mut self, n: usize) -> Option<u32> {
        (0..n).try_fold(0, |v, _| Some(v << 1 | self.flag()? as u32))
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos += n;
        (self.pos <= self.bits.len()).then_some(())
    }

    /// An Exp-Golomb number.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1 << zeros) - 1 + self.u(zeros)?)
    }

    fn skip_ue(&mut self, n: u32) -> Option<()> {
        (0..n).try_for_each(|_| self.ue().map(|_| ()))
    }

    fn len(&self) -> usize {
        self.bits.len()
    }

    fn put(&mut self, n: usize, v: u32) {
        self.bits.extend((0..n).rev().map(|i| v >> i & 1 == 1));
    }

    fn put_ue(&mut self, v: u32) {
        let len = (v + 1).ilog2() as usize;
        self.put(len, 0);
        self.put(len + 1, v + 1);
    }

    fn copy(&mut self, from: &Bits, range: std::ops::Range<usize>) {
        self.bits.extend_from_slice(&from.bits[range]);
    }

    fn bytes(&self) -> Vec<u8> {
        let byte = |c: &[bool]| (0..8).fold(0, |v, i| v << 1 | *c.get(i).unwrap_or(&false) as u8);
        self.bits.chunks(8).map(byte).collect()
    }
}

/// Without the emulation prevention bytes.
fn unescape(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { (zeros + 1).min(2) } else { 0 };
        out.push(b);
    }
    out
}

/// Appends `data` with emulation prevention bytes.
fn escape(data: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in data {
        if zeros == 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_avcc_as_annex_b() {
        let mut out = Vec::new();
        from_avcc(&[0, 0, 0, 2, 0x65, 0xaa, 0, 0, 0, 1, 0x41], 4, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0xaa, 0, 0, 0, 1, 0x41]);
        out.clear();
        from_avcc(&[0, 2, 0x65, 0xaa], 2, &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0x65, 0xaa]);
        assert!(from_avcc(&[0, 0, 0, 9, 0x65], 4, &mut Vec::new()).is_none());
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// `max_num_ref_frames`, `max_num_reorder_frames` and `max_dec_frame_buffering`.
    fn frames(sps: &[u8]) -> Option<(u32, u32, u32)> {
        let mut r = Bits::new(unescape(&sps[1..]));
        let refs = skip_to_vui(&mut r)?;
        if !r.flag()? {
            return None;
        }
        skip_to_restriction(&mut r)?;
        if !r.flag()? {
            return None;
        }
        r.skip(1)?;
        r.skip_ue(4)?;
        Some((refs, r.ue()?, r.ue()?))
    }

    // From VideoToolbox: its low-latency mode (devenjarvis/minirun#29), and its default
    // mode with a VUI (clintcan/macrdp#228) and without one (trycua/cua#8711).
    const LOW_LATENCY: &str = "27640c1fac13146026029792a6a0404040f0804268";
    const DEFAULT_VUI: &str = "2742001fab4020030d3701010102";
    const DEFAULT: &str = "2742c028ab403c0113f2a0";
    // From x264: this server's stream, and three that may reorder: with HRD, in 4:4:4 and
    // interlaced.
    const X264: &str = "6764002aacb403c0113f2e02d4043419000003000100000300788f1832a0";
    const HRD: &str =
        "6764002aacec0780227e5c3a5280000003008000003c7020000989680004c4b5269803c60c4e";
    const FULL_CHROMA: &str = "67f4002a919c803c0113f1380880000003008000003c078c1889";
    const INTERLACED: &str = "674d403eeca03c0227ef0110000003001000000789f1e3d960";
    // Hand-made: scaling lists for 4:4:4, picture order count type 1.
    const LISTS: &str = "67f4002891b2a4924924924908c815280418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602080418082010602a16c400004e204803c0113403c20106480";

    #[test]
    fn says_frames_are_not_reordered() {
        for (sps, want) in [
            (DEFAULT_VUI, "2742001fab4020030d3701010107840215"),
            (DEFAULT, "2742c028ab403c0113f2c03c2010a8"),
            // LOW_LATENCY with its restriction cleared gets the encoder's own bytes back.
            ("27640c1fac13146026029792a6a040404040", LOW_LATENCY),
        ] {
            assert_eq!(without_reordering(&hex(sps)), Some(hex(want)), "{sps}");
        }
        for sps in [HRD, FULL_CHROMA, INTERLACED, LISTS].map(hex) {
            let (refs, reorder, buffered) = frames(&sps).unwrap();
            assert!(reorder > 0);
            let out = without_reordering(&sps).unwrap();
            assert_eq!(frames(&out), Some((refs, 0, buffered)));
            assert_eq!(without_reordering(&out), None);
        }
    }

    #[test]
    fn leaves_other_parameter_sets_alone() {
        // Already right, a PPS, nothing, and an SPS with data after its VUI.
        for nal in [
            LOW_LATENCY,
            X264,
            "68ce3c80",
            "",
            "67",
            "2742c028ab403c0113f2a4",
        ] {
            assert_eq!(without_reordering(&hex(nal)), None, "{nal}");
        }
    }

    #[test]
    fn survives_damaged_parameter_sets() {
        for sps in [
            LOW_LATENCY,
            DEFAULT_VUI,
            DEFAULT,
            X264,
            HRD,
            FULL_CHROMA,
            INTERLACED,
            LISTS,
        ]
        .map(hex)
        {
            for n in 0..sps.len() {
                without_reordering(&sps[..n]);
            }
            for bit in 8..sps.len() * 8 {
                for flips in [1u8, 3, 0xff] {
                    let mut bad = sps.clone();
                    bad[bit / 8] ^= flips << (bit % 8);
                    if let Some(out) = without_reordering(&bad) {
                        assert_eq!(frames(&out).unwrap().1, 0);
                    }
                }
            }
        }
    }
}
