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
}
