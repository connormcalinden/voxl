//! GTK lays out and scrolls the real tabs in their final order. During a drag,
//! draw the moving tab last and let its neighbours slide into their new slots.

use adw::prelude::*;
use gtk::{glib, graphene, subclass::prelude::*};
use std::cell::RefCell;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Track {
        pub(super) drag: RefCell<Option<(gtk::Widget, f64)>>,
        pub(super) slides: RefCell<Vec<(glib::WeakRef<gtk::Widget>, adw::TimedAnimation)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Track {
        const NAME: &'static str = "VoxlTabTrack";
        type Type = super::Track;
        type ParentType = gtk::Box;
    }

    impl ObjectImpl for Track {}
    impl BoxImpl for Track {}

    impl WidgetImpl for Track {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let obj = self.obj();
            let drag = self.drag.borrow();
            let mut slides = self.slides.borrow_mut();
            slides.retain(|(_, a)| a.state() == adw::AnimationState::Playing);
            if drag.is_none() && slides.is_empty() {
                return self.parent_snapshot(snapshot);
            }
            let draw = |tab: &gtk::Widget, offset: f64| {
                snapshot.save();
                snapshot.translate(&graphene::Point::new(offset.round() as f32, 0.0));
                obj.snapshot_child(tab, snapshot);
                snapshot.restore();
            };
            let mut child = obj.first_child();
            while let Some(tab) = child {
                child = tab.next_sibling();
                if drag.as_ref().is_some_and(|(moving, _)| moving == &tab) {
                    continue;
                }
                let offset = slides
                    .iter()
                    .find(|(w, _)| w.upgrade().as_ref() == Some(&tab))
                    .map_or(0.0, |(_, a)| a.value());
                draw(&tab, offset);
            }
            if let Some((tab, offset)) = &*drag
                && tab.parent().as_ref() == Some(obj.upcast_ref())
            {
                draw(tab, *offset);
            }
        }
    }
}

glib::wrapper! {
    pub struct Track(ObjectSubclass<imp::Track>)
        @extends gtk::Box, gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget, gtk::Orientable;
}

impl Track {
    fn slide(&self, tab: &gtk::Widget, mut offset: f64) {
        if !self.settings().is_gtk_enable_animations() {
            return;
        }
        let mut slides = self.imp().slides.borrow_mut();
        if let Some(i) = slides
            .iter()
            .position(|(w, _)| w.upgrade().as_ref() == Some(tab))
        {
            let (_, old) = slides.swap_remove(i);
            offset += old.value();
            old.pause();
        }
        let weak = self.downgrade();
        let target = adw::CallbackAnimationTarget::new(move |_| {
            if let Some(track) = weak.upgrade() {
                track.queue_draw();
            }
        });
        let animation = adw::TimedAnimation::new(self, offset, 0., 200, target);
        animation.play();
        slides.push((tab.downgrade(), animation));
    }

    pub(super) fn follow(&self, tab: &gtk::Widget, shift: isize, step: f64, offset: f64) {
        if self.imp().drag.borrow().is_none() {
            // The selected button is translucent. Cover text underneath while moving.
            tab.add_css_class("background");
        }
        self.imp().drag.replace(Some((tab.clone(), offset)));
        let mut peer = tab.clone();
        for _ in 0..shift.unsigned_abs() {
            let next = if shift > 0 {
                peer.next_sibling()
            } else {
                peer.prev_sibling()
            };
            let Some(next) = next else { break };
            self.slide(&next, if shift > 0 { step } else { -step });
            peer = next;
        }
        self.queue_draw();
    }

    pub(super) fn release(&self) {
        if let Some((tab, offset)) = self.imp().drag.take() {
            tab.remove_css_class("background");
            self.slide(&tab, offset);
            self.queue_draw();
        }
    }
}
