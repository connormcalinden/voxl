//! Mirrors VoxlProtocol/ClipboardSync.swift.

use bytes::Bytes;
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

#[derive(Clone, PartialEq, Eq)]
pub enum ClipboardItem {
    Text(String),
    Png(Bytes),
}

impl ClipboardItem {
    pub const MAX_BYTES: usize = 16 << 20;
    const PNG_HEADER: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    /// Screen out empty, oversized and truncated messages before replacing the clipboard.
    pub fn is_valid(&self) -> bool {
        match self {
            Self::Text(s) => !s.is_empty() && s.len() <= Self::MAX_BYTES,
            // Signature, IHDR and IEND take at least 45 bytes.
            Self::Png(png) => {
                (45..=Self::MAX_BYTES).contains(&png.len()) && png.starts_with(Self::PNG_HEADER)
            }
        }
    }

    /// Do not retain the clipboard or a large screenshot just to recognise an echo.
    fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        match self {
            Self::Text(s) => hash.update(s.as_bytes()),
            Self::Png(png) => hash.update(png),
        }
        hash.finalize().into()
    }
}

/// A machine may write while focused, or once just after leaving voxl if the
/// local clipboard hasn't changed while the remote copy was in flight.
pub struct RemoteClipboardGate {
    grace_duration: Duration,
    focused: bool,
    grace: Option<(Instant, u64)>,
    last_synced: Option<(u64, [u8; 32])>,
}

impl Default for RemoteClipboardGate {
    fn default() -> Self {
        Self::new(Self::DEFAULT_GRACE)
    }
}

impl RemoteClipboardGate {
    pub const DEFAULT_GRACE: Duration = Duration::from_secs(1);

    pub fn new(grace_duration: Duration) -> Self {
        Self {
            grace_duration,
            focused: false,
            grace: None,
            last_synced: None,
        }
    }

    /// Allow grace only when focus leaves for another app. A second loss of
    /// focus must not extend the deadline.
    pub fn set_focused(
        &mut self,
        focused: bool,
        allow_grace: bool,
        change_count: u64,
        now: Instant,
    ) {
        if focused || !allow_grace {
            self.grace = None;
        } else if self.focused {
            self.grace = Some((now, change_count));
        }
        self.focused = focused;
    }

    /// Remember an explicit paste so its echo won't discard richer local formats.
    pub fn note_sent(&mut self, item: &ClipboardItem, change_count: u64) {
        if item.is_valid() {
            self.last_synced = Some((change_count, item.fingerprint()));
        }
    }

    /// Call after a successful write with the new local counter.
    pub fn note_written(&mut self, item: &ClipboardItem, change_count: u64) {
        self.last_synced = Some((change_count, item.fingerprint()));
        if !self.focused {
            self.grace = None;
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.grace_duration);
    }

    pub fn should_apply(
        &mut self,
        item: &ClipboardItem,
        focused: bool,
        other_window_is_key: bool,
        change_count: u64,
        now: Instant,
    ) -> bool {
        if !item.is_valid() {
            return false;
        }
        if focused || other_window_is_key {
            self.set_focused(focused, false, change_count, now);
            if !focused {
                return false;
            }
        } else {
            let Some((left_at, count)) = self.grace else {
                return false;
            };
            if count != change_count || now.saturating_duration_since(left_at) > self.grace_duration
            {
                self.grace = None;
                return false;
            }
        }
        !self.last_synced.is_some_and(|(count, fingerprint)| {
            count == change_count && fingerprint == item.fingerprint()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClipboardItem::{Png, Text};

    fn text(value: &str) -> ClipboardItem {
        Text(value.into())
    }

    fn sliced_png() -> Bytes {
        let mut message = vec![0x04];
        message.extend_from_slice(ONE_PIXEL_PNG);
        Bytes::from(message).slice(1..)
    }

    #[test]
    fn validates_text_and_png_payloads() {
        assert!(text("hello, 世界\n📝").is_valid());
        assert!(!text("").is_valid());
        assert!(Png(Bytes::from_static(ONE_PIXEL_PNG)).is_valid());
        assert!(Png(sliced_png()).is_valid());
        assert!(!Png(Bytes::new()).is_valid());
        assert!(!Png(sliced_png().slice(..16)).is_valid());
        assert!(!Png(Bytes::from_static(&[0xff; 64])).is_valid());
        let mut oversized = ONE_PIXEL_PNG.to_vec();
        oversized.resize(ClipboardItem::MAX_BYTES + 1, 0);
        assert!(!Png(oversized.into()).is_valid());
        let mut s = "ß".repeat(ClipboardItem::MAX_BYTES / 2);
        s.push('a');
        assert!(!Text(s).is_valid());
    }

    #[test]
    fn only_a_focused_machine_may_write() {
        let now = Instant::now();
        let mut gate = RemoteClipboardGate::default();
        assert!(!gate.should_apply(&text("bg"), false, false, 1, now));
        assert!(gate.should_apply(&text("active"), true, false, 1, now));
        gate.note_written(&text("active"), 2);
        gate.set_focused(false, false, 2, now);
        assert!(!gate.should_apply(&text("hidden"), false, false, 2, now));
    }

    #[test]
    fn switching_apps_allows_one_late_copy() {
        let mut gate = RemoteClipboardGate::default();
        let now = Instant::now();
        gate.set_focused(true, false, 10, now);
        gate.set_focused(false, true, 10, now);
        gate.set_focused(false, true, 10, now + Duration::from_millis(100));
        let copy = text("copied before switching");
        assert!(gate.should_apply(&copy, false, false, 10, now + Duration::from_millis(250)));
        gate.note_written(&copy, 11);
        assert!(!gate.should_apply(
            &text("later"),
            false,
            false,
            11,
            now + Duration::from_millis(300)
        ));
        assert!(!gate.should_apply(
            &text("later"),
            false,
            false,
            10,
            now + Duration::from_millis(300)
        ));
    }

    #[test]
    fn grace_expires_and_respects_local_copies_and_other_windows() {
        let now = Instant::now();
        let at = |ms| now + Duration::from_millis(ms);
        for (other_window, count, time) in [(false, 1, 501), (false, 2, 100), (true, 1, 50)] {
            let mut gate = RemoteClipboardGate::new(Duration::from_millis(500));
            gate.set_focused(true, false, 1, now);
            gate.set_focused(false, true, 1, now);
            gate.set_focused(false, true, 1, at(40));
            let copy = text("in flight");
            if time == 501 {
                assert!(gate.should_apply(&copy, false, false, 1, at(500)));
            }
            assert!(!gate.should_apply(&copy, false, other_window, count, at(time)));
            assert!(!gate.should_apply(&copy, false, false, 1, at(time + 10)));
        }
    }

    #[test]
    fn suppresses_echoes_until_the_local_clipboard_changes() {
        let now = Instant::now();
        let mut gate = RemoteClipboardGate::default();
        gate.note_sent(&text("rich text"), 5);
        gate.note_sent(&text(""), 5);
        assert!(!gate.should_apply(&text("rich text"), true, false, 5, now));
        let remote = text("from remote");
        assert!(gate.should_apply(&remote, true, false, 5, now));
        gate.note_written(&remote, 6);
        assert!(!gate.should_apply(&remote, true, false, 6, now));
        assert!(gate.should_apply(&remote, true, false, 7, now));
        gate.note_written(&remote, 8);
        gate.note_sent(&Png(Bytes::from_static(ONE_PIXEL_PNG)), 8);
        assert!(!gate.should_apply(&Png(sliced_png()), true, false, 8, now));
        assert!(gate.should_apply(&Png(Bytes::from_static(OTHER_PNG)), true, false, 8, now));
    }

    #[test]
    fn reset_clears_grace_and_deduplication() {
        let now = Instant::now();
        let mut gate = RemoteClipboardGate::default();
        let copy = text("hello");
        gate.set_focused(true, false, 3, now);
        gate.note_sent(&copy, 3);
        gate.set_focused(false, true, 3, now);
        gate.reset();
        assert!(!gate.should_apply(&copy, false, false, 3, now));
        assert!(gate.should_apply(&copy, true, false, 3, now));
    }

    const ONE_PIXEL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    const OTHER_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8,
        0xFF, 0xFF, 0x3F, 0x00, 0x05, 0xFE, 0x02, 0xFE, 0xDC, 0xCC, 0x59, 0xE7, 0x00, 0x00, 0x00,
        0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
}
