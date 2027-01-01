//! Mirrors VoxlProtocol/BarReveal.swift.

/// In full screen the title bar appears after a rest on the top edge and
/// stays until the pointer has left the bar.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BarReveal {
    shown: bool,
    since: Option<f64>,
    edge_in_use: bool,
}

impl BarReveal {
    pub const SHOW_DELAY: f64 = 0.4;
    pub const HIDE_DELAY: f64 = 0.25;
    const EDGE: f64 = 1.0;

    pub fn is_shown(&self) -> bool {
        self.shown
    }

    /// No need to check again until the pointer moves.
    pub fn is_settled(&self) -> bool {
        !self.shown && self.since.is_none()
    }

    /// Depth and bar bottom are measured from the top of the window. None
    /// means outside. A held button or open menu freezes visibility. Time
    /// is in monotonic seconds.
    pub fn update(&mut self, depth: Option<f64>, bar: f64, held: bool, now: f64) {
        let at_edge = depth.is_some_and(|d| d <= Self::EDGE);
        if !at_edge {
            self.edge_in_use = false;
        } else if held && !self.shown {
            // The click belongs to the machine until the pointer leaves the edge.
            self.edge_in_use = true;
        }

        let should_change = if self.shown {
            depth.is_none_or(|d| d > bar)
        } else {
            at_edge && !self.edge_in_use
        };
        if held || !should_change {
            self.since = None;
            return;
        }
        let delay = if self.shown {
            Self::HIDE_DELAY
        } else {
            Self::SHOW_DELAY
        };
        if now - *self.since.get_or_insert(now) >= delay {
            self.shown = !self.shown;
            self.since = None;
        }
    }

    /// Show immediately for a menu in the bar.
    pub fn show(&mut self) {
        self.shown = true;
        self.since = None;
    }

    /// How much of the window a menu bar covers, using bottom-up screen coordinates.
    pub fn menu_bar_overlap(window_top: f64, screen_top: f64, menu_bar: f64) -> f64 {
        (window_top - (screen_top - menu_bar)).max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reveal(mut state: BarReveal, held: bool, steps: &[(f64, f64)]) -> BarReveal {
        for &(time, depth) in steps {
            state.update(Some(depth), 64.0, held, time);
        }
        state
    }

    #[test]
    fn shows_once_the_pointer_rests_on_the_edge() {
        let bar = BarReveal::default();
        let waiting = reveal(bar, false, &[(0.0, 0.0), (0.3, 0.0)]);
        assert!(!waiting.is_shown() && !waiting.is_settled());
        assert!(reveal(bar, false, &[(0.0, 0.0), (0.3, 1.0), (0.5, 0.0)]).is_shown());
        assert!(reveal(bar, false, &[(0.0, -20.0), (0.5, -20.0)]).is_shown());
    }

    #[test]
    fn remote_top_bar_does_not_reveal_it() {
        let bar = BarReveal::default();
        assert!(!reveal(bar, false, &[(0.0, 5.0), (5.0, 5.0)]).is_shown());
        assert!(
            !reveal(
                bar,
                false,
                &[(0.0, 0.0), (0.3, 5.0), (0.5, 0.0), (0.8, 0.0)]
            )
            .is_shown()
        );
    }

    #[test]
    fn edge_click_or_drag_belongs_to_the_remote_until_the_pointer_leaves() {
        let clicked = reveal(BarReveal::default(), true, &[(0.1, 0.0)]);
        let after = reveal(clicked, false, &[(0.2, 0.0), (5.0, 0.0)]);
        assert!(!after.is_shown() && after.is_settled());
        assert!(reveal(after, false, &[(6.0, 30.0), (7.0, 0.0), (7.5, 0.0)]).is_shown());
    }

    #[test]
    fn hides_once_the_pointer_has_left() {
        let mut shown = BarReveal::default();
        shown.show();
        assert!(reveal(shown, false, &[(0.0, 0.0), (1.0, 30.0), (9.0, 64.0)]).is_shown());
        assert!(
            reveal(
                shown,
                false,
                &[(0.0, 65.0), (0.1, 60.0), (0.3, 65.0), (0.4, 65.0)]
            )
            .is_shown()
        );
        assert!(!reveal(shown, false, &[(0.0, 65.0), (0.3, 65.0)]).is_shown());
        assert!(reveal(shown, true, &[(0.0, 300.0), (9.0, 300.0)]).is_shown());
        shown.update(None, 64.0, false, 0.0);
        shown.update(None, 64.0, false, 0.3);
        assert!(!shown.is_shown());
    }

    #[test]
    fn bar_sits_below_the_menu_bar() {
        assert_eq!(BarReveal::menu_bar_overlap(900.0, 900.0, 24.0), 24.0);
        assert_eq!(BarReveal::menu_bar_overlap(944.0, 982.0, 38.0), 0.0);
        assert_eq!(BarReveal::menu_bar_overlap(1876.0, 1900.0, 24.0), 0.0);
    }
}
