use super::*;
use gtk::gdk::ScrollUnit;
use voxl_client_core::protocol::Command;

type Point = (i32, i32);

#[derive(Default)]
pub(super) struct Pointer {
    pending: Cell<Option<Point>>,
    last: Cell<Option<Point>>,
    scheduled: Cell<bool>,
}

impl Pointer {
    pub(super) fn attach(session: &Rc<Session>) {
        let widget = session.view.widget();
        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(session);
        let moved = move |_: &gtk::EventControllerMotion, x, y| {
            let Some(s) = weak.upgrade() else { return };
            if s.input.accepts(&s)
                && let Some(at) = s.view.desktop_point(x, y)
            {
                s.input.pointer.queue(&s, at);
            }
        };
        motion.connect_enter(moved.clone());
        motion.connect_motion(moved);
        widget.add_controller(motion);

        // GTK keeps delivering events to the pressed widget until the last button
        // comes up. A click gesture would lose simultaneous buttons and long drags.
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(session);
        events.connect_event(move |_, event| {
            let Some(s) = weak.upgrade().filter(|s| s.input.accepts(s)) else {
                return glib::Propagation::Proceed;
            };
            let pointer = &s.input.pointer;
            if let Some(button) = event.downcast_ref::<gdk::ButtonEvent>() {
                let number = button.button();
                if !matches!(number, 1..=3 | 8 | 9) {
                    return glib::Propagation::Proceed;
                }
                let down = event.event_type() == gdk::EventType::ButtonPress;
                if down {
                    s.view.widget().grab_focus();
                    s.input.sync_pointer_modifiers(&s, event);
                }
                let command = s.input.held.borrow_mut().button(number, down);
                if let Some(command) = command {
                    pointer.flush(&s);
                    if let Some(at) = position(&s, event) {
                        pointer.send(&s, at);
                    }
                    s.send(command);
                }
            } else if let Some(wheel) = event.downcast_ref::<gdk::ScrollEvent>() {
                s.input.sync_pointer_modifiers(&s, event);
                pointer.flush(&s);
                if let Some(at) = position(&s, event) {
                    pointer.send(&s, at);
                }
                if let Some(command) =
                    scroll(wheel.deltas(), wheel.unit(), s.view.desktop_per_view())
                {
                    s.send(command);
                }
            } else {
                return glib::Propagation::Proceed;
            }
            glib::Propagation::Stop
        });
        widget.add_controller(events);
    }

    fn queue(&self, s: &Rc<Session>, at: Point) {
        self.pending.set(Some(at));
        if self.scheduled.replace(true) {
            return;
        }
        let weak = Rc::downgrade(s);
        s.view.widget().add_tick_callback(move |_, _| {
            if let Some(s) = weak.upgrade() {
                let pointer = &s.input.pointer;
                pointer.scheduled.set(false);
                if s.input.accepts(&s) {
                    pointer.flush(&s);
                } else {
                    pointer.clear();
                }
            }
            glib::ControlFlow::Break
        });
    }

    fn flush(&self, s: &Session) {
        if let Some(at) = self.pending.take() {
            self.send(s, at);
        }
    }

    fn send(&self, s: &Session, (x, y): Point) {
        if self.last.replace(Some((x, y))) != Some((x, y)) {
            s.send(Command::Move { x, y });
        }
    }

    pub(super) fn clear(&self) {
        self.pending.set(None);
        self.last.set(None);
    }
}

fn position(s: &Session, event: &gdk::Event) -> Option<Point> {
    let widget = s.view.widget();
    let native = widget.native()?;
    // Scroll events don't carry a position. Use the seat pointer for those.
    let (x, y) = event.position().or_else(|| {
        let pointer = event.seat()?.pointer()?;
        let (x, y, _) = native.surface()?.device_position(&pointer)?;
        Some((x, y))
    })?;
    let (nx, ny) = native.surface_transform();
    let point = gtk::graphene::Point::new((x - nx) as f32, (y - ny) as f32);
    let local = native.compute_point(widget, &point)?;
    let (x, y) = (f64::from(local.x()), f64::from(local.y()));
    s.view.desktop_point(x, y)
}

fn scroll((dx, dy): (f64, f64), unit: ScrollUnit, scale: f64) -> Option<Command> {
    // GDK and voxl both count down and right as positive.
    let k = if unit == ScrollUnit::Wheel { 40.0 } else { 1.0 } * scale;
    let (dx, dy) = (dx * k, dy * k);
    (dx.abs() >= 0.05 || dy.abs() >= 0.05).then_some(Command::Scroll { dx, dy })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_and_touchpad_scale_to_desktop_pixels() {
        assert_eq!(
            scroll((0.5, -1.), ScrollUnit::Wheel, 1.5),
            Some(Command::Scroll { dx: 30., dy: -60. })
        );
        assert_eq!(
            scroll((-1.25, 0.375), ScrollUnit::Surface, 2.),
            Some(Command::Scroll { dx: -2.5, dy: 0.75 })
        );
        assert_eq!(scroll((0.0, 0.024), ScrollUnit::Surface, 2.), None);
        assert_eq!(scroll((0., 0.), ScrollUnit::Wheel, 1.), None);
    }
}
