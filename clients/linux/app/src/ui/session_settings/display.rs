//! Which display is streamed, its size, and how fast. What a machine doesn't offer isn't shown.

use crate::{display::DisplayChange, model::AppModel, session::Session, settings};
use adw::prelude::*;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use voxl_client_core::protocol::Display;

const RATES: &[u32] = &[30, 60, 90, 120, 144, 165, 240];
const SCALES: &[u32] = &[100, 150, 200];

/// A combo row whose choices can be replaced without reporting a choice.
struct Choice {
    row: adw::ComboRow,
    quiet: Cell<bool>,
}

impl Choice {
    fn new(title: &str, subtitle: &str) -> Rc<Self> {
        Rc::new(Self {
            row: adw::ComboRow::builder()
                .title(title)
                .subtitle(subtitle)
                .use_markup(false)
                .build(),
            quiet: Cell::default(),
        })
    }

    fn fill(&self, names: &[String], selected: usize) {
        self.quiet.set(true);
        let same = self
            .row
            .model()
            .and_downcast::<gtk::StringList>()
            .is_some_and(|l| {
                l.n_items() as usize == names.len()
                    && (0..)
                        .zip(names)
                        .all(|(i, n)| l.string(i).is_some_and(|s| s == *n))
            });
        if !same {
            let names: Vec<_> = names.iter().map(|n| n.replace('\0', "")).collect();
            let names: Vec<_> = names.iter().map(String::as_str).collect();
            self.row.set_model(Some(&gtk::StringList::new(&names)));
        }
        self.row.set_selected(selected as u32);
        self.quiet.set(false);
    }

    fn on_choice(self: &Rc<Self>, f: impl Fn(usize) + 'static) {
        let weak = Rc::downgrade(self);
        self.row.connect_selected_notify(move |row| {
            let chosen = row.selected();
            if weak.upgrade().is_some_and(|c| !c.quiet.get())
                && chosen != gtk::INVALID_LIST_POSITION
            {
                f(chosen as usize);
            }
        });
    }
}

struct Page {
    session: Rc<Session>,
    display: Rc<Choice>,
    rate: Rc<Choice>,
    scale: Rc<Choice>,
    displays: RefCell<Vec<Display>>,
    rates: RefCell<Vec<u32>>,
    nothing: adw::PreferencesGroup,
    shown: adw::PreferencesGroup,
}

pub(super) fn page(_model: &Rc<AppModel>, session: &Rc<Session>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Display")
        .icon_name("video-display-symbolic")
        .build();
    let this = Rc::new(Page {
        session: session.clone(),
        display: Choice::new(
            "Display",
            "Switches it for everyone connected to this machine",
        ),
        rate: Choice::new(
            "Frame Rate",
            "More than your screen can show only costs work",
        ),
        scale: Choice::new("Desktop Size", "How large things are on the other machine"),
        displays: RefCell::default(),
        rates: RefCell::default(),
        nothing: adw::PreferencesGroup::builder()
            .description("Connect to this machine to choose its display and frame rate.")
            .build(),
        shown: adw::PreferencesGroup::new(),
    });
    page.add(&this.nothing);
    for row in [&this.display.row, &this.rate.row, &this.scale.row] {
        this.shown.add(row);
    }
    page.add(&this.shown);

    let picture = adw::PreferencesGroup::new();
    let sharpen = adw::SwitchRow::builder()
        .title("Sharpen Upscaled Video")
        .subtitle("When the desktop is smaller than this window")
        .active(settings::sharpening(session.id))
        .build();
    let s = session.clone();
    sharpen.connect_active_notify(move |row| {
        settings::set_sharpening(s.id, row.is_active());
        s.view.set_sharpening(row.is_active());
    });
    picture.add(&sharpen);
    page.add(&picture);

    let weak = Rc::downgrade(&this);
    this.display.on_choice(move |i| {
        let Some(page) = weak.upgrade() else { return };
        let chosen = page.displays.borrow().get(i).map(|d| d.id);
        match chosen {
            Some(id) => page.session.display.show(id),
            None => page.session.display.match_window(),
        }
    });
    let weak = Rc::downgrade(&this);
    this.rate.on_choice(move |i| {
        let Some(page) = weak.upgrade() else { return };
        let rate = i
            .checked_sub(1)
            .and_then(|i| page.rates.borrow().get(i).copied());
        let id = page.session.id;
        settings::change_session(|s| match rate {
            Some(rate) => drop(s.frame_rate.insert(id, rate)),
            None => drop(s.frame_rate.remove(&id)),
        });
        page.session.request_frame_rate();
    });
    let id = session.id;
    this.scale.on_choice(move |i| {
        let percent = i.checked_sub(1).and_then(|i| SCALES.get(i).copied());
        settings::change_session(|s| match percent {
            Some(percent) => drop(s.scale.insert(id, percent)),
            None => drop(s.scale.remove(&id)),
        });
    });

    this.refresh();
    // The listener keeps the page's state alive, and goes with the page.
    let listener = session.display.changed.connect(glib::clone!(
        #[strong]
        this,
        move |change| {
            if *change == DisplayChange::Updated {
                this.refresh();
            }
        }
    ));
    let session = session.clone();
    page.connect_destroy(move |_| session.display.changed.disconnect(listener));
    page
}

impl Page {
    fn refresh(&self) {
        let s = &self.session;
        let hello = s.hello();
        let max = hello.as_ref().map_or(0, |h| h.max_frame_rate);
        let saved = settings::session();

        let displays = s.display.available();
        let mut names: Vec<_> = displays.iter().map(|d| d.name.clone()).collect();
        if s.display.can_match() {
            names.push("Match this window".into());
        }
        let selected = s
            .display
            .selected()
            .and_then(|id| displays.iter().position(|d| d.id == id))
            .unwrap_or(names.len().saturating_sub(1));
        self.display.row.set_visible(names.len() > 1);
        self.displays.replace(displays);
        self.display.fill(&names, selected);

        let mut rates: Vec<_> = RATES.iter().copied().filter(|r| *r < max).collect();
        rates.push(max);
        let screen = s.screen_rate.get();
        let mut names = vec![if screen > 0 {
            format!("Match this screen ({} fps)", screen.min(max))
        } else {
            "Match this screen".into()
        }];
        names.extend(rates.iter().map(|r| {
            if *r == max {
                format!("{r} fps (host limit)")
            } else {
                format!("{r} fps")
            }
        }));
        // A choice made for a faster host stays saved, and means this one's limit.
        let selected = saved.frame_rate.get(&s.id).map_or(0, |rate| {
            1 + rates
                .iter()
                .position(|r| r >= rate)
                .unwrap_or(rates.len() - 1)
        });
        self.rate.row.set_visible(max > 0);
        self.rates.replace(rates);
        self.rate.fill(&names, selected);

        let resizes = s.display.resizes();
        self.scale.row.set_visible(resizes);
        let mut names = vec!["What the machine prefers".to_owned()];
        names.extend(SCALES.iter().map(|p| format!("{p}%")));
        let selected = saved
            .scale
            .get(&s.id)
            .and_then(|p| SCALES.iter().position(|s| s == p))
            .map_or(0, |i| i + 1);
        self.scale.fill(&names, selected);

        let any = max > 0 || resizes || self.display.row.is_visible();
        self.shown.set_visible(any);
        self.nothing.set_visible(hello.is_none());
    }
}
