//! The machines this one can wake over its network, and its own network cards.
//! Mirrors web/src/client/machines.ts.

use crate::{model::AppModel, session::Session};
use adw::prelude::*;
use gtk::glib;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::future::Future;
use std::rc::Rc;
use std::time::{Duration, Instant};
use voxl_client_core::files::FileClient;
use voxl_client_core::wake::{self, MAX_PEERS, Machines, Peer};

const WAKE_LIMIT: Duration = Duration::from_secs(90);
const POLL: Duration = Duration::from_secs(3);

struct Page {
    model: Rc<AppModel>,
    session: Rc<Session>,
    page: glib::WeakRef<adw::PreferencesPage>,
    list: adw::PreferencesGroup,
    about: adw::PreferencesGroup,
    add: gtk::Button,
    rows: RefCell<Vec<gtk::Widget>>,
    cards: RefCell<Vec<gtk::Widget>>,
    shown: RefCell<Option<Machines>>,
    /// Until when to look for a machine after Wake.
    waiting: RefCell<HashMap<String, Instant>>,
    /// What to say under a machine's name.
    notes: RefCell<HashMap<String, String>>,
    /// Answers to earlier questions don't count.
    generation: Cell<u64>,
}

pub(super) fn page(model: &Rc<AppModel>, session: &Rc<Session>) -> adw::PreferencesPage {
    let page = adw::PreferencesPage::builder()
        .title("Wake")
        .icon_name("system-shutdown-symbolic")
        .build();
    let add = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("Add a Machine to Wake")
        .css_classes(["flat"])
        .valign(gtk::Align::Center)
        .sensitive(false)
        .build();
    let this = Rc::new(Page {
        model: model.clone(),
        session: session.clone(),
        page: page.downgrade(),
        list: adw::PreferencesGroup::builder()
            .title("Machines It Can Wake")
            .description("Looking…")
            .header_suffix(&add)
            .build(),
        about: adw::PreferencesGroup::builder()
            .title("This Machine")
            .visible(false)
            .build(),
        add: add.clone(),
        rows: RefCell::default(),
        cards: RefCell::default(),
        shown: RefCell::default(),
        waiting: RefCell::default(),
        notes: RefCell::default(),
        generation: Cell::default(),
    });
    page.add(&this.list);
    page.add(&this.about);
    let weak = Rc::downgrade(&this);
    add.connect_clicked(move |_| {
        if let Some(page) = weak.upgrade() {
            page.edit(None);
        }
    });
    // Ask the machine only while someone looks at the page, which keeps its state.
    page.connect_map(move |_| this.refresh());
    page
}

impl Page {
    fn client(&self) -> Option<FileClient> {
        let password = self.session.password()?;
        self.session.is_started().then(|| {
            FileClient::new(self.session.machine(), password).with_patience(Duration::from_secs(8))
        })
    }

    /// Runs a request on the connection's threads and its answer here.
    fn ask<T: Send + 'static>(
        self: &Rc<Self>,
        work: impl Future<Output = T> + Send + 'static,
        then: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        let task = self.model.runtime().spawn(work);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Ok(answer) = task.await
                && let Some(page) = weak.upgrade()
            {
                then(&page, answer);
            }
        });
    }

    fn refresh(self: &Rc<Self>) {
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        let Some(client) = self.client() else {
            return self.unavailable("Connect to this machine to see what it can wake.");
        };
        self.ask(async move { wake::list(&client).await }, move |page, answer| {
            if page.generation.get() != generation {
                return;
            }
            match answer {
                Ok(machines) => page.show(machines),
                // A machine that is waking may be the one everything goes through.
                Err(_) if !page.waiting.borrow().is_empty() => {}
                Err(_) => page.unavailable(
                    "This machine can’t wake others: its voxl is older, only lets you watch, or isn’t answering.",
                ),
            }
            page.watch(generation);
        });
    }

    fn unavailable(&self, why: &str) {
        self.list.set_description(Some(why));
        self.add.set_sensitive(false);
        self.about.set_visible(false);
        for row in self.rows.take() {
            self.list.remove(&row);
        }
        self.shown.take();
    }

    /// Looks again while a machine is waking and someone is looking at the page.
    fn watch(self: &Rc<Self>, generation: u64) {
        let now = Instant::now();
        let late: Vec<_> = self
            .waiting
            .borrow()
            .iter()
            .filter(|(_, until)| now >= **until)
            .map(|(name, _)| name.clone())
            .collect();
        for name in late {
            self.waiting.borrow_mut().remove(&name);
            self.note(
                &name,
                "No answer after 90 seconds. Check that waking over the network is switched on there, and that it’s on the same network.",
            );
        }
        if self.waiting.borrow().is_empty() {
            return;
        }
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(POLL, move || {
            if let Some(page) = weak.upgrade()
                && page.generation.get() == generation
                && page.page.upgrade().is_some_and(|p| p.is_mapped())
            {
                page.refresh();
            }
        });
    }

    fn note(self: &Rc<Self>, name: &str, text: &str) {
        self.notes.borrow_mut().insert(name.into(), text.into());
        let shown = self.shown.take();
        if let Some(machines) = shown {
            self.show(machines);
        }
    }

    fn show(self: &Rc<Self>, machines: Machines) {
        for peer in &machines.peers {
            if peer.awake == Some(true) && self.waiting.borrow_mut().remove(&peer.name).is_some() {
                self.notes
                    .borrow_mut()
                    .insert(peer.name.clone(), "It’s awake.".into());
            }
        }
        self.add.set_sensitive(machines.peers.len() < MAX_PEERS);
        self.list
            .set_description(Some(if machines.peers.is_empty() {
                "Add a machine on the same network as this one to wake it from here."
            } else {
                "Sleeping machines on the same network as this one."
            }));
        for row in self.rows.take() {
            self.list.remove(&row);
        }
        for peer in &machines.peers {
            let row = self.row(peer);
            self.list.add(&row);
            self.rows.borrow_mut().push(row.upcast());
        }

        for row in self.cards.take() {
            self.about.remove(&row);
        }
        let mut cards = machines.about.macs.clone();
        // Waking works best over a cable.
        cards.sort_by_key(|card| !card.wired);
        let mut rows: Vec<gtk::Widget> = Vec::new();
        for card in cards {
            let kind = if card.wired { "wired" } else { "Wi-Fi" };
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(&card.mac)
                .subtitle(format!("MAC address · {}, {kind}", card.name))
                .build();
            let copy = gtk::Button::builder()
                .icon_name("edit-copy-symbolic")
                .tooltip_text("Copy MAC Address")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            copy.connect_clicked(move |button| button.clipboard().set_text(&card.mac));
            row.add_suffix(&copy);
            rows.push(row.upcast());
        }
        for warning in &machines.about.warnings {
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(warning.replace('`', ""))
                .title_selectable(true)
                .build();
            row.add_prefix(&gtk::Image::from_icon_name("dialog-warning-symbolic"));
            rows.push(row.upcast());
        }
        for row in &rows {
            self.about.add(row);
        }
        self.about.set_visible(!rows.is_empty());
        self.cards.replace(rows);
        self.shown.replace(Some(machines));
    }

    fn row(self: &Rc<Self>, peer: &Peer) -> adw::ActionRow {
        let waiting = self.waiting.borrow().contains_key(&peer.name);
        let state = match peer.awake {
            _ if waiting => "Waking…",
            Some(true) => "Awake",
            // It may as well be off, or its voxl may not be running.
            Some(false) => "Not answering",
            None => "State unknown",
        };
        let mut subtitle = format!("{state} · {}", peer.mac);
        if let Some(note) = self.notes.borrow().get(&peer.name) {
            subtitle.push('\n');
            subtitle.push_str(note);
        }
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(&peer.name)
            .subtitle(subtitle)
            .build();
        let wake = gtk::Button::builder()
            .label("Wake")
            .valign(gtk::Align::Center)
            .sensitive(!waiting)
            .build();
        let edit = gtk::Button::builder()
            .icon_name("document-edit-symbolic")
            .tooltip_text("Edit")
            .valign(gtk::Align::Center)
            .css_classes(["flat"])
            .build();
        let (weak, p) = (Rc::downgrade(self), peer.clone());
        wake.connect_clicked(move |button| {
            button.set_sensitive(false);
            if let Some(page) = weak.upgrade() {
                page.wake(&p);
            }
        });
        let (weak, p) = (Rc::downgrade(self), peer.clone());
        edit.connect_clicked(move |_| {
            if let Some(page) = weak.upgrade() {
                page.edit(Some(p.clone()));
            }
        });
        row.add_suffix(&wake);
        row.add_suffix(&edit);
        row
    }

    fn wake(self: &Rc<Self>, peer: &Peer) {
        let Some(client) = self.client() else { return };
        let peer = peer.clone();
        let name = peer.name.clone();
        self.ask(
            async move { wake::wake(&client, &name).await },
            move |page, answer| match answer {
                Ok(()) if peer.url.is_some() => {
                    page.waiting
                        .borrow_mut()
                        .insert(peer.name.clone(), Instant::now() + WAKE_LIMIT);
                    page.note(
                        &peer.name,
                        "Wake signal sent. Waiting up to 90 seconds for an answer.",
                    );
                    page.watch(page.generation.get());
                }
                Ok(()) => page.note(
                    &peer.name,
                    "Wake signal sent. Add its voxl address to see here when it’s awake.",
                ),
                Err(e) => page.note(&peer.name, &e.to_string()),
            },
        );
    }

    fn edit(self: &Rc<Self>, peer: Option<Peer>) {
        let Some(parent) = self.page.upgrade() else {
            return;
        };
        let name = adw::EntryRow::builder().title("Name").build();
        let mac = adw::EntryRow::builder().title("MAC Address").build();
        let url = adw::EntryRow::builder()
            .title("voxl Address (optional)")
            .input_purpose(gtk::InputPurpose::Url)
            .build();
        if let Some(peer) = &peer {
            name.set_text(&peer.name.replace('\0', ""));
            mac.set_text(&peer.mac.replace('\0', ""));
            url.set_text(&peer.url.clone().unwrap_or_default().replace('\0', ""));
        }
        let fields = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        for row in [&name, &mac, &url] {
            fields.append(row);
        }
        let problem = gtk::Label::builder()
            .wrap(true)
            .xalign(0.)
            .visible(false)
            .css_classes(["error"])
            .build();
        let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
        content.append(&fields);
        content.append(&problem);
        let dialog = adw::AlertDialog::builder()
            .heading(if peer.is_some() {
                "Edit Machine"
            } else {
                "Add a Machine to Wake"
            })
            .body("Its MAC address is on this page when you’re connected to it.")
            .extra_child(&content)
            .build();
        dialog.add_response("cancel", "Cancel");
        if peer.is_some() {
            dialog.add_response("remove", "Remove");
            dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
        }
        dialog.add_response("save", if peer.is_some() { "Save" } else { "Add" });
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        let check = glib::clone!(
            #[weak]
            dialog,
            #[weak]
            name,
            #[weak]
            mac,
            #[weak]
            url,
            #[weak]
            problem,
            move || {
                let why = Peer::new(&name.text(), &mac.text(), &url.text()).err();
                dialog.set_response_enabled("save", why.is_none());
                // Nobody has made a mistake in an empty field yet.
                let why = why.filter(|_| !name.text().is_empty() && !mac.text().is_empty());
                problem.set_visible(why.is_some());
                problem.set_label(&why.unwrap_or_default());
            }
        );
        check();
        for row in [&name, &mac, &url] {
            let check = check.clone();
            row.connect_changed(move |_| check());
        }
        let weak = Rc::downgrade(self);
        let before = peer.map(|p| p.name);
        dialog.connect_response(None, move |_, response| {
            let Some(page) = weak.upgrade() else { return };
            let peer = match response {
                "save" => match Peer::new(&name.text(), &mac.text(), &url.text()) {
                    Ok(peer) => Some(peer),
                    Err(_) => return,
                },
                "remove" => None,
                _ => return,
            };
            let Some(client) = page.client() else { return };
            let before = before.clone();
            page.ask(
                async move { wake::change(&client, before.as_deref(), peer).await },
                |page, answer| {
                    if let Err(why) = answer
                        && let Some(parent) = page.page.upgrade()
                    {
                        let dialog =
                            adw::AlertDialog::new(Some("The List Wasn’t Saved"), Some(&why));
                        dialog.add_response("ok", "OK");
                        dialog.present(Some(&parent));
                    }
                    page.refresh();
                },
            );
        });
        dialog.present(Some(&parent));
    }
}
