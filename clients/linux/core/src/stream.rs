//! Mirrors VoxlProtocol/{VideoStream,FrameAssembler,AnnexB}.swift.

use crate::protocol::{Hello, Stripe};
use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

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
        if self.ended || self.stream().map(|s| s.id) != Some(stream) {
            return false;
        }
        let Some(slot) = self.pictures.get_mut(stripe) else {
            return false;
        };
        *slot = Some(picture);
        true
    }

    /// A snapshot from the top down, only once every stripe has arrived.
    pub fn picture(&self) -> Option<Vec<P>>
    where
        P: Clone,
    {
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
        Self {
            pending: HashMap::new(),
            order: VecDeque::new(),
        }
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
        // The server caps its pipeline at 80 frames (rate.rs). A bogus part count
        // mustn't keep decoded pictures behind an incomplete frame forever.
        if self.order.len() >= 128 && !self.pending.contains_key(&frame) {
            self.reset();
        }
        self.pending.entry(frame).or_insert_with(|| {
            self.order.push_back(frame);
            Pending {
                missing: parts,
                parts: Vec::new(),
            }
        });
    }

    /// A dropped part counts too. Even an empty frame needs its acknowledgement.
    pub fn finish(&mut self, frame: u32, part: Option<P>) -> Vec<Frame<P>> {
        let mut done = Vec::new();
        let Some(f) = self.pending.get_mut(&frame) else {
            return done;
        };
        if f.missing == 0 {
            return done;
        }
        f.missing -= 1;
        if let Some(part) = part {
            f.parts.push(part);
        }
        while let Some(&id) = self.order.front() {
            let Entry::Occupied(entry) = self.pending.entry(id) else {
                break;
            };
            if entry.get().missing != 0 {
                break;
            }
            self.order.pop_front();
            done.push(Frame {
                id,
                parts: entry.remove().parts,
            });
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
            } else if data[i..i + 3] == [0, 0, 1] {
                return i;
            } else {
                i += 1;
            }
        }
        data.len()
    }
    let mut rest = &data[start_code(data)..];
    std::iter::from_fn(move || {
        loop {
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
        let Some(ServerMessage::Hello(h)) = ServerMessage::parse_text(&json) else {
            panic!("not a hello")
        };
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
        let done = a.finish(1, Some("1b"));
        assert_eq!(done.len(), 2);
        assert_eq!((done[0].id, &done[0].parts[..]), (1, &["1a", "1b"][..]));
        assert_eq!((done[1].id, &done[1].parts[..]), (2, &["2a"][..]));
    }

    #[test]
    fn a_frame_that_cannot_be_decoded_is_still_acked() {
        let mut a = FrameAssembler::<String>::new();
        a.expect(7, 2);
        assert!(a.finish(7, None).is_empty());
        assert_eq!(
            a.finish(7, None),
            [Frame {
                id: 7,
                parts: vec![]
            }]
        );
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
        assert_eq!(
            a.finish(2, Some(2)),
            [Frame {
                id: 2,
                parts: vec![2]
            }]
        );
    }

    #[test]
    fn incomplete_frames_cannot_hold_all_later_pictures_forever() {
        let mut a = FrameAssembler::new();
        a.expect(0, 0);
        assert!(a.finish(0, None).is_empty());
        a.expect(1, 2);
        assert!(a.finish(1, Some(1)).is_empty());
        for id in 2..=256 {
            a.expect(id, 1);
            a.finish(id, Some(id));
        }
        a.expect(257, 1);
        assert_eq!(a.finish(257, Some(257))[0].id, 257);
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
            assert_eq!(
                nal_units(stream).collect::<Vec<_>>(),
                [sps, pps, slice1, slice2]
            );
            // Recreate the length-prefixed slices expected by the Swift decoder.
            let mut avcc = Vec::new();
            for unit in nal_units(stream).filter(|u| !matches!(u[0] & 31, 7..=9)) {
                avcc.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                avcc.extend_from_slice(unit);
            }
            assert_eq!(
                avcc,
                [&[0, 0, 0, 6], slice1, &[0, 0, 0, 2], slice2].concat()
            );
        }
        for empty in [&[][..], short, long, &[0, 0, 1, 0, 0, 1, 0, 0]] {
            assert_eq!(nal_units(empty).next(), None);
        }
        let repeated = [long, sps, short, &[0x27, 1], &[0, 0, 0]].concat();
        assert_eq!(parameter_sets(&repeated), (Some(&[0x27, 1][..]), None));
    }

    #[test]
    fn input_waits_for_a_picture_of_every_stream() {
        let mut r = StreamReadiness::default();
        r.began(1);
        assert!(!r.takes_input() && !r.has_picture());
        r.presented(1);
        assert!(r.takes_input() && r.has_picture());

        r.disconnected();
        r.began(2);
        assert!(!r.takes_input() && !r.has_picture());
        r.presented(1);
        assert!(!r.takes_input() && !r.has_picture());
        r.presented(2);
        assert!(r.takes_input());

        // On resize the picture stays, but clicks would miss.
        r.began(3);
        assert!(!r.takes_input() && r.has_picture());
        // The draw can be reported before the stream is.
        r.presented(4);
        assert!(!r.takes_input());
        r.began(4);
        assert!(r.takes_input());
        r.paused();
        assert!(!r.takes_input() && r.has_picture());
    }

    /// A two-stripe screen with a controllable number of working textures and a fake clock.
    #[derive(Default)]
    struct Screen {
        canvas: StreamCanvas<usize>,
        readiness: StreamReadiness,
        now: Duration,
        draws: usize,
        retries: VecDeque<(Duration, u64)>,
        textures: usize,
        gpu_failed: bool,
    }

    impl Screen {
        fn begin(&mut self) -> u64 {
            let video = stream("[[0,240],[240,240]]");
            let id = video.id;
            self.canvas.begin(video);
            self.readiness.began(id);
            id
        }

        fn frame(&mut self, id: u64, textures: usize) {
            self.textures = textures;
            for i in 0..2 {
                assert!(self.canvas.add(i, i, id));
            }
            self.draw(id);
        }

        fn draw(&mut self, id: u64) {
            let Some(picture) = self.canvas.picture() else {
                return;
            };
            self.draws += 1;
            let stripes = picture.iter().filter(|&&i| i < self.textures).count();
            self.finish(id, stripes);
        }

        fn finish(&mut self, id: u64, stripes: usize) {
            match self.canvas.drew(id, stripes, !self.gpu_failed) {
                AfterDrawing::Nothing => {}
                AfterDrawing::Presented => self.readiness.presented(id),
                AfterDrawing::Retry(delay) => {
                    assert!(!delay.is_zero());
                    self.retries.push_back((self.now + delay, id));
                }
            }
        }

        fn wait(&mut self, millis: u64) {
            let end = self.now + Duration::from_millis(millis);
            while let Some(&(at, id)) = self.retries.front() {
                if at > end {
                    break;
                }
                self.retries.pop_front();
                self.now = at;
                if self.canvas.retry(id) {
                    self.draw(id);
                }
            }
            self.now = end;
        }
    }

    #[test]
    fn incomplete_first_draw_recovers_on_a_still_desktop() {
        for stripes in [0, 1] {
            let mut screen = Screen::default();
            let id = screen.begin();
            screen.finish(id, 0);
            assert!(screen.retries.is_empty());
            screen.frame(id, stripes);
            assert!(!screen.readiness.takes_input() && !screen.readiness.has_picture());
            assert_eq!(screen.retries.len(), 1);
            screen.textures = 2;
            screen.wait(50);
            assert!(!screen.readiness.takes_input());
            assert_eq!(screen.draws, 1);
            screen.wait(100);
            assert!(screen.readiness.takes_input());
            assert_eq!(screen.draws, 2);
            assert!(screen.retries.is_empty());
        }
    }

    #[test]
    fn whole_first_draw_needs_no_retry() {
        let mut screen = Screen::default();
        let id = screen.begin();
        screen.frame(id, 2);
        assert!(screen.readiness.takes_input() && screen.retries.is_empty());
    }

    #[test]
    fn gpu_failure_is_retried() {
        let mut screen = Screen::default();
        let id = screen.begin();
        screen.gpu_failed = true;
        screen.frame(id, 2);
        assert!(!screen.readiness.takes_input());
        assert_eq!(screen.retries.len(), 1);
        screen.gpu_failed = false;
        screen.wait(100);
        assert!(screen.readiness.takes_input());
    }

    #[test]
    fn repeated_failures_retry_at_a_steady_pace() {
        let mut screen = Screen::default();
        let id = screen.begin();
        for _ in 0..20 {
            screen.frame(id, 0);
        }
        assert_eq!(screen.retries.len(), 1);
        screen.draws = 0;
        screen.wait(2050);
        assert_eq!(screen.draws, 20);
        assert_eq!(screen.retries.len(), 1);
    }

    #[test]
    fn retries_stop_when_the_picture_is_there() {
        let mut screen = Screen::default();
        let id = screen.begin();
        screen.frame(id, 1);
        screen.frame(id, 2);
        assert!(screen.readiness.takes_input());
        screen.wait(1000);
        assert_eq!(screen.draws, 2);
        assert!(screen.retries.is_empty());
    }

    #[test]
    fn new_stream_has_its_own_retries() {
        let mut screen = Screen::default();
        let old = screen.begin();
        screen.frame(old, 0);
        let new = screen.begin();
        screen.finish(old, 2);
        screen.finish(old, 1);
        assert!(!screen.readiness.takes_input());
        assert_eq!(screen.retries, [(Duration::from_millis(100), old)]);
        screen.wait(1000);
        assert_eq!(screen.draws, 1);
        assert!(screen.retries.is_empty());

        screen.frame(new, 0);
        assert!(!screen.readiness.takes_input());
        assert_eq!(screen.retries, [(Duration::from_millis(1100), new)]);
        screen.textures = 2;
        screen.wait(100);
        assert!(screen.readiness.takes_input());
    }

    #[test]
    fn retries_stop_when_stream_ends() {
        let mut screen = Screen::default();
        let id = screen.begin();
        screen.frame(id, 0);
        screen.canvas.end(id);
        screen.wait(1000);
        assert_eq!(screen.draws, 1);
        assert!(screen.retries.is_empty());
        let next = screen.begin();
        screen.canvas.end(id);
        screen.frame(next, 0);
        assert_eq!(screen.retries.len(), 1);
    }

    #[test]
    fn draws_after_the_first_picture_change_nothing() {
        let mut screen = Screen::default();
        let id = screen.begin();
        screen.frame(id, 2);
        let ready = screen.readiness.clone();
        screen.frame(id, 0);
        screen.gpu_failed = true;
        screen.frame(id, 0);
        assert_eq!(screen.readiness, ready);
        assert!(screen.retries.is_empty());
        assert_eq!(screen.canvas.picture(), Some(vec![0, 1]));
    }

    #[test]
    fn a_late_frame_cannot_replace_the_last_picture_after_disconnect() {
        let mut canvas = StreamCanvas::new();
        let video = stream("[]");
        let id = video.id;
        canvas.begin(video);
        assert!(canvas.add("last", 0, id));
        canvas.end(id);
        assert!(!canvas.add("late", 0, id));
        assert_eq!(canvas.picture(), Some(vec!["last"]));
    }
}
