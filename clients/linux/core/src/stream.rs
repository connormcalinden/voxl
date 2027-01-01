//! Mirrors VoxlProtocol/{VideoStream,FrameAssembler,AnnexB}.swift.

use crate::protocol::{Hello, Stripe};
use std::collections::{hash_map::Entry, HashMap, VecDeque};
use std::time::Duration;
use std::sync::atomic::{AtomicU64, Ordering};

/// One start of a machine's video: after a hello, or when a hidden tab is shown again.
/// Whatever belongs to an earlier one is out of date.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoStream {
    /// Later streams have higher numbers, across all connections.
    pub id: u64,
    pub width: u32,
    pub height: u32,
    pub stripes: Vec<Stripe>,
}

impl VideoStream {
    pub fn new(hello: &Hello) -> Self {
        static LAST: AtomicU64 = AtomicU64::new(0);
        Self {
            id: LAST.fetch_add(1, Ordering::Relaxed) + 1,
            width: hello.width,
            height: hello.height,
            stripes: hello.stripes.clone(),
        }
    }
}

/// Whether what's on screen is the machine as it is now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StreamReadiness {
    current: Option<u64>,
    latest_presented: u64,
    has_picture: bool,
}

impl StreamReadiness {
    /// Clicks and keys land where the user sees them.
    pub fn takes_input(&self) -> bool {
        self.current == Some(self.latest_presented)
    }
    /// There's a picture from this connection, maybe from before the tab was hidden.
    pub fn has_picture(&self) -> bool {
        self.has_picture
    }
    pub fn began(&mut self, id: u64) {
        self.current = Some(id);
        self.has_picture |= self.takes_input();
    }
    pub fn presented(&mut self, id: u64) {
        self.latest_presented = self.latest_presented.max(id);
        self.has_picture |= self.takes_input();
    }
    pub fn paused(&mut self) {
        self.current = None;
    }
    pub fn disconnected(&mut self) {
        self.current = None;
        self.has_picture = false;
    }
}

/// What to do after a draw, until the first whole picture reaches the display.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterDrawing {
    Nothing,
    Presented,
    /// On a still desktop there may be no next frame to trigger another draw.
    Retry(Duration),
}

/// The last picture of each stripe. A frame only replaces the ones that changed.
pub struct StreamCanvas<P> {
    stream: Option<VideoStream>,
    pictures: Vec<Option<P>>,
    presented: bool,
    ended: bool,
    retry_pending: bool,
}

impl<P> Default for StreamCanvas<P> {
    fn default() -> Self {
        Self {
            stream: None,
            pictures: Vec::new(),
            presented: false,
            ended: false,
            retry_pending: false,
        }
    }
}

impl<P> StreamCanvas<P> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stream(&self) -> Option<&VideoStream> {
        self.stream.as_ref()
    }

    pub fn begin(&mut self, stream: VideoStream) {
        if stream.id <= self.stream().map_or(0, |s| s.id) {
            return;
        }
        self.pictures.clear();
        self.pictures.resize_with(stream.stripes.len(), || None);
        self.stream = Some(stream);
        self.presented = false;
        self.ended = false;
        self.retry_pending = false;
    }

    /// Reject late pictures from an old decoder and stripes outside the layout.
    pub fn add(&mut self, picture: P, stripe: usize, stream: u64) -> bool {
        if self.stream().map(|s| s.id) != Some(stream) {
            return false;
        }
        let Some(slot) = self.pictures.get_mut(stripe) else {
            return false;
        };
        *slot = Some(picture);
        true
    }

    /// A snapshot from the top down, only once every stripe has arrived.
    pub fn picture(&self) -> Option<Vec<P>> where P: Clone {
        self.stream()?;
        self.pictures.iter().cloned().collect()
    }

    pub fn drew(&mut self, stream: u64, stripes: usize, completed: bool) -> AfterDrawing {
        if self.stream().map(|s| s.id) != Some(stream) || self.presented || self.ended {
            return AfterDrawing::Nothing;
        }
        if completed && stripes == self.pictures.len() {
            self.presented = true;
            return AfterDrawing::Presented;
        }
        if self.retry_pending || self.pictures.iter().any(Option::is_none) {
            return AfterDrawing::Nothing;
        }
        self.retry_pending = true;
        AfterDrawing::Retry(Duration::from_millis(100))
    }

    /// Called when the delay expires. A newer draw or stream may have made it unnecessary.
    pub fn retry(&mut self, stream: u64) -> bool {
        if self.stream().map(|s| s.id) != Some(stream) {
            return false;
        }
        self.retry_pending = false;
        !self.presented && !self.ended
    }

    pub fn end(&mut self, stream: u64) {
        if self.stream().map(|s| s.id) == Some(stream) {
            self.ended = true;
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Frame<P> {
    pub id: u32,
    pub parts: Vec<P>,
}

struct Pending<P> {
    missing: usize,
    parts: Vec<P>,
}

/// Reassembles decoded stripes in arrival order, even when frame ids wrap.
pub struct FrameAssembler<P> {
    pending: HashMap<u32, Pending<P>>,
    order: VecDeque<u32>,
}

impl<P> Default for FrameAssembler<P> {
    fn default() -> Self {
        Self { pending: HashMap::new(), order: VecDeque::new() }
    }
}

impl<P> FrameAssembler<P> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Called for each arriving stripe, before decoding it.
    pub fn expect(&mut self, frame: u32, parts: usize) {
        if parts == 0 {
            return;
        }
        self.pending.entry(frame).or_insert_with(|| {
            self.order.push_back(frame);
            Pending { missing: parts, parts: Vec::new() }
        });
    }

    /// A dropped part counts too. Even an empty frame needs its acknowledgement.
    pub fn finish(&mut self, frame: u32, part: Option<P>) -> Vec<Frame<P>> {
        let mut done = Vec::new();
        let Some(f) = self.pending.get_mut(&frame) else { return done };
        if f.missing == 0 {
            return done;
        }
        f.missing -= 1;
        if let Some(part) = part {
            f.parts.push(part);
        }
        while let Some(&id) = self.order.front() {
            let Entry::Occupied(entry) = self.pending.entry(id) else { break };
            if entry.get().missing != 0 {
                break;
            };
            self.order.pop_front();
            done.push(Frame { id, parts: entry.remove().parts });
        }
        done
    }

    pub fn reset(&mut self) {
        self.pending.clear();
        self.order.clear();
    }
}

/// Non-empty Annex B NAL units including their header, without start codes or padding.
/// libavcodec takes the original packet, so there's no need to copy the slices.
pub fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    fn start_code(data: &[u8]) -> usize {
        let mut i = 0;
        while i + 2 < data.len() {
            if data[i + 2] > 1 {
                i += 3;
            } else if data[i..i+3] == [0, 0, 1] {
                return i;
            } else {
                i += 1;
            }
        }
        data.len()
    }
    let mut rest = &data[start_code(data)..];
    std::iter::from_fn(move || loop {
        let payload = rest.get(3..)?;
        let (mut unit, next) = payload.split_at(start_code(payload));
        rest = next;
        // A four-byte start code leaves one extra zero on the preceding unit.
        while let Some(shorter) = unit.strip_suffix(&[0]) {
            unit = shorter;
        }
        if !unit.is_empty() {
            return Some(unit);
        }
    })
}

/// The last sequence and picture parameter sets in an Annex B packet.
pub fn parameter_sets(data: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let (mut sps, mut pps) = (None, None);
    for unit in nal_units(data) {
        match unit[0] & 0x1f {
            7 => sps = Some(unit),
            8 => pps = Some(unit),
            _ => {}
        }
    }
    (sps, pps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ServerMessage;

    fn stream(stripes: &str) -> VideoStream {
        let json = format!(r#"{{"t":"hello","w":640,"h":480,"stripes":{stripes}}}"#);
        let Some(ServerMessage::Hello(h)) = ServerMessage::parse_text(&json) else { panic!("not a hello") };
        VideoStream::new(&h)
    }

    #[test]
    fn fewer_stripes_at_the_same_size_leave_none_behind() {
        let mut canvas = StreamCanvas::new();
        let two = stream("[[0,240],[240,240]]");
        canvas.begin(two.clone());
        canvas.add("top", 0, two.id);
        assert_eq!(canvas.picture(), None);
        canvas.add("bottom", 1, two.id);
        assert_eq!(canvas.picture(), Some(vec!["top", "bottom"]));
        canvas.add("updated", 0, two.id);
        assert_eq!(canvas.picture(), Some(vec!["updated", "bottom"]));
        let one = stream("[]");
        canvas.begin(one.clone());
        assert_eq!(canvas.picture(), None);
        canvas.add("whole", 0, one.id);
        assert_eq!(canvas.picture(), Some(vec!["whole"]));
    }

    #[test]
    fn late_streams_and_stray_stripes_are_ignored() {
        let mut canvas = StreamCanvas::new();
        let old = stream("[]");
        let new = stream("[]");
        canvas.begin(old.clone());
        canvas.begin(new.clone());
        assert!(canvas.add("new", 0, new.id));
        assert!(!canvas.add("late", 0, old.id));
        canvas.begin(old.clone());
        assert_eq!(canvas.stream(), Some(&new));
        assert_eq!(canvas.picture(), Some(vec!["new"]));
        let news = [old.id, new.id, new.id].map(|id| canvas.drew(id, 1, true));
        use AfterDrawing::*;
        assert_eq!(news, [Nothing, Presented, Nothing]);
        assert!(!canvas.add("stray", 1, new.id));
    }

    #[test]
    fn frames_come_out_whole_and_in_order() {
        let mut a = FrameAssembler::new();
        a.expect(1, 2);
        a.expect(1, 2);
        a.expect(2, 1);
        assert!(a.finish(1, Some("1a")).is_empty());
        assert!(a.finish(2, Some("2a")).is_empty());
        assert!(a.finish(2, Some("duplicate")).is_empty());
        assert_eq!(a.finish(1, Some("1b")), [
            Frame { id: 1, parts: vec!["1a", "1b"] },
            Frame { id: 2, parts: vec!["2a"] },
        ]);
    }

    #[test]
    fn a_frame_that_cannot_be_decoded_is_still_acked() {
        let mut a = FrameAssembler::<String>::new();
        a.expect(7, 2);
        assert!(a.finish(7, None).is_empty());
        assert_eq!(a.finish(7, None), [Frame { id: 7, parts: vec![] }]);
    }

    #[test]
    fn frame_ids_wrap() {
        let mut a = FrameAssembler::new();
        a.expect(u32::MAX, 1);
        a.expect(0, 1);
        assert!(a.finish(0, Some(0)).is_empty());
        let done = a.finish(u32::MAX, Some(1));
        assert_eq!(done.iter().map(|f| f.id).collect::<Vec<_>>(), [u32::MAX, 0]);
    }

    #[test]
    fn reset_forgets_old_frames() {
        let mut a = FrameAssembler::new();
        a.expect(1, 1);
        a.reset();
        assert!(a.finish(1, Some(1)).is_empty());
        a.expect(2, 1);
        assert_eq!(a.finish(2, Some(2)), [Frame { id: 2, parts: vec![2] }]);
    }

    #[test]
    fn annex_b_units_and_parameter_sets() {
        let sps: &[u8] = &[0x67, 100, 0, 52];
        let pps: &[u8] = &[0x68, 0xee, 0x3c];
        let slice1: &[u8] = &[0x65, 0, 0, 3, 1, 9];
        let slice2: &[u8] = &[0x65, 0x42];
        let long: &[u8] = &[0, 0, 0, 1];
        let short: &[u8] = &[0, 0, 1];
        let data = [long, sps, long, pps, short, slice1, short, slice2].concat();
        let padded = [&[7][..], &data].concat();
        for stream in [&data[..], &padded[1..]] {
            assert_eq!(parameter_sets(stream), (Some(sps), Some(pps)));
            assert_eq!(nal_units(stream).collect::<Vec<_>>(), [sps, pps, slice1, slice2]);
            // Recreate the length-prefixed slices expected by the Swift decoder.
            let mut avcc = Vec::new();
            for unit in nal_units(stream).filter(|u| !matches!(u[0] & 31, 7..=9)) {
                avcc.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                avcc.extend_from_slice(unit);
            }
            assert_eq!(avcc, [&[0, 0, 0, 6], slice1, &[0, 0, 0, 2], slice2].concat());
        }
        for empty in [&[][..], short, long, &[0,0,1,0,0,1,0,0]] {
            assert_eq!(nal_units(empty).next(), None);
        }
        let repeated = [long, sps, short, &[0x27, 1], &[0, 0, 0]].concat();
        assert_eq!(parameter_sets(&repeated), (Some(&[0x27, 1][..]), None));
    }
}
