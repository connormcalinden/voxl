use crate::model::{AppModel, ModelChange};
use crate::session::Session;
use gtk::{Align, Orientation, glib, prelude::*};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;
use voxl_client_core::{connection::ConnectionState, form::CertificateChange};

pub(super) fn attach(page: &gtk::Overlay, model: &Rc<AppModel>, session: &Rc<Session>) {
    // Keep the stream mapped behind the message. Its first draw ends the wait.
    let shade = gtk::DrawingArea::new();
    shade.set_draw_func(|_, cr, _, _| {
        cr.set_source_rgba(0., 0., 0., 0.65);
        let _ = cr.paint();
    });
    page.add_overlay(&shade);
    let status = gtk::Box::new(Orientation::Vertical, 0);
    page.add_overlay(&status);

    page.connect_map(glib::clone!(
        #[weak]
        model,
        #[weak]
        session,
        move |_| focus(&model, &session)
    ));

    // A status notification can also mean a resize, or a tab being hidden.
    // Don't restart the delay or discard the password in those cases.
    let last = RefCell::new(None);
    let update = glib::clone!(
        #[weak]
        model,
        #[weak]
        session,
        #[weak]
        status,
        #[weak]
        shade,
        move |change: &ModelChange| {
            if *change == ModelChange::Overview {
                focus(&model, &session);
                return;
            }
            if *change != ModelChange::Session(session.id) {
                return;
            }
            let state = session.state();
            let live = session.is_live();
            let key = (
                state.clone(),
                live,
                session.was_live(),
                session.machine().name,
            );
            if last.borrow().as_ref() == Some(&key) {
                return;
            }
            last.replace(Some(key));
            if let Some(old) = status.first_child() {
                status.remove(&old);
            }
            let reconnecting = !live
                && session.was_live()
                && matches!(
                    state,
                    ConnectionState::Reconnecting | ConnectionState::Connected
                );
            shade.set_visible(reconnecting);
            status.set_visible(!live);
            session
                .view
                .widget()
                .set_focusable(state == ConnectionState::Connected);
            if !live {
                if reconnecting {
                    status.remove_css_class("background");
                } else {
                    status.add_css_class("background");
                }
                let message = message(&model, &session, state, reconnecting);
                message.set_hexpand(true);
                message.set_vexpand(true);
                status.append(&message);
            }
            focus(&model, &session);
        }
    );
    update(&ModelChange::Session(session.id));
    let listener = model.changed.connect(update);
    page.connect_destroy(glib::clone!(
        #[weak]
        model,
        move |_| model.changed.disconnect(listener)
    ));
}

fn focus(model: &AppModel, session: &Session) {
    let view = session.view.widget();
    if view.is_mapped() && !model.is_showing_all() && session.state() == ConnectionState::Connected
    {
        view.grab_focus();
    }
}

fn message(
    model: &Rc<AppModel>,
    session: &Rc<Session>,
    state: ConnectionState,
    reconnecting: bool,
) -> gtk::Widget {
    use ConnectionState::*;
    let machine = session.machine();
    let name = &machine.name;
    let page = adw::StatusPage::new();
    let content = gtk::Box::new(Orientation::Vertical, 16);
    let actions = gtk::Box::new(Orientation::Horizontal, 8);
    actions.set_halign(Align::Center);
    let retryable = !matches!(state, WrongPassword | UnknownCertificate(_));
    let (title, icon, detail): (String, _, _) = match state {
        Connected | Connecting | Reconnecting | Disconnected => {
            return waiting(if reconnecting || state == Reconnecting {
                format!("Reconnecting to “{name}”…")
            } else {
                format!("Connecting to “{name}”…")
            });
        }
        Unreachable => (
            format!("“{name}” Isn’t Responding"),
            "network-offline-symbolic",
            "It may be asleep, turned off or on another network.".into(),
        ),
        NotRunning => (
            "voxl Isn’t Running".into(),
            "computer-fail-symbolic",
            format!("Start voxl on “{name}” and it will connect automatically."),
        ),
        PasswordUnavailable(reason) => (
            "Password Unavailable".into(),
            "changes-prevent-symbolic",
            reason,
        ),
        Refused(reason) => ("Connection Refused".into(), "dialog-error-symbolic", reason),
        WrongPassword => {
            content.append(&password(model, session, &page));
            (
                "Password Needed".into(),
                "dialog-password-symbolic",
                format!("The saved password for “{name}” wasn’t accepted."),
            )
        }
        UnknownCertificate(fingerprint) => {
            let change = CertificateChange::new(&machine.url, machine.certificate, fingerprint);
            let host = &change.host;
            content.append(&fingerprints(&change));
            let trust = gtk::Button::with_label("Trust New Certificate");
            let id = session.id;
            trust.connect_clicked(glib::clone!(
                #[weak]
                model,
                move |_| model.trust(&change.presented, id)
            ));
            actions.append(&trust);
            if change.trusted.is_some() {
                (
                    "Certificate Changed".into(),
                    "security-low-symbolic",
                    format!(
                        "“{host}” no longer has the certificate you trusted. Continue only if you know why it changed."
                    ),
                )
            } else {
                (
                    "Trust This Machine?".into(),
                    "security-medium-symbolic",
                    format!(
                        "“{host}” uses a certificate it made itself. voxl will remember it and warn you if it changes."
                    ),
                )
            }
        }
    };
    if retryable {
        let retry = gtk::Button::with_label("Try Again");
        retry.add_css_class("suggested-action");
        retry.connect_clicked(glib::clone!(
            #[weak]
            session,
            move |_| session.retry()
        ));
        actions.append(&retry);
    }
    let edit = gtk::Button::with_label("Edit Machine…");
    edit.connect_clicked(glib::clone!(
        #[weak]
        model,
        #[weak]
        session,
        move |button| super::super::editor::present(
            &model,
            button.upcast_ref(),
            model.machine(session.id)
        )
    ));
    actions.append(&edit);
    content.append(&actions);
    page.set_icon_name(Some(icon));
    page.set_title(&title);
    page.set_description(Some(&glib::markup_escape_text(&detail.replace('\0', "�"))));
    page.set_child(Some(&content));
    page.upcast()
}

fn waiting(text: String) -> gtk::Widget {
    let row = gtk::Box::builder()
        .spacing(10)
        .halign(Align::Center)
        .valign(Align::Center)
        .visible(false)
        .build();
    row.add_css_class("osd");
    row.add_css_class("toolbar");
    row.append(&gtk::Spinner::builder().spinning(true).build());
    row.append(&gtk::Label::builder().label(text).wrap(true).build());
    // A new state drops the old row, cancelling its message.
    let weak = row.downgrade();
    glib::timeout_add_local_once(Duration::from_millis(400), move || {
        if let Some(row) = weak.upgrade() {
            row.set_visible(true);
        }
    });
    row.upcast()
}

fn password(model: &Rc<AppModel>, session: &Session, page: &adw::StatusPage) -> gtk::Box {
    let row = gtk::Box::new(Orientation::Horizontal, 8);
    row.set_halign(Align::Center);
    let entry = gtk::PasswordEntry::builder()
        .placeholder_text("Password")
        .show_peek_icon(true)
        .width_request(220)
        .build();
    let connect = gtk::Button::with_label("Connect");
    connect.add_css_class("suggested-action");
    connect.set_sensitive(false);
    entry.connect_map(glib::clone!(
        #[weak]
        model,
        move |entry| {
            if !model.is_showing_all() {
                entry.grab_focus();
            }
        }
    ));
    entry.connect_changed(glib::clone!(
        #[weak]
        connect,
        move |entry| connect.set_sensitive(!entry.text().is_empty())
    ));
    entry.connect_activate(glib::clone!(
        #[weak]
        connect,
        move |_| {
            if connect.is_sensitive() {
                connect.emit_clicked();
            }
        }
    ));
    let id = session.id;
    connect.connect_clicked(glib::clone!(
        #[weak]
        model,
        #[weak]
        page,
        #[weak]
        row,
        #[weak]
        entry,
        move |_| {
            let Some(machine) = model.machine(id) else {
                return;
            };
            let password = entry.text().to_string();
            if password.is_empty() || !row.is_sensitive() {
                return;
            }
            row.set_sensitive(false);
            model.save(machine, Some(password), move |result| {
                if let Err(error) = result {
                    page.set_description(Some(&glib::markup_escape_text(&error.to_string())));
                    row.set_sensitive(true);
                    entry.grab_focus();
                }
            });
        }
    ));
    row.append(&entry);
    row.append(&connect);
    row
}

fn fingerprints(change: &CertificateChange) -> gtk::Box {
    let rows = gtk::Box::new(Orientation::Vertical, 6);
    rows.set_halign(Align::Center);
    rows.add_css_class("caption");
    let titles = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    let row = |title: &str, fingerprint: &str| {
        let line = gtk::Box::new(Orientation::Horizontal, 12);
        let name = gtk::Label::new(Some(title));
        name.set_valign(Align::Start);
        name.set_xalign(0.);
        titles.add_widget(&name);
        line.append(&name);
        let mut text = fingerprint.replace('\0', "�");
        if let Some((middle, _)) = text.char_indices().nth(48) {
            text.insert(middle, '\n');
        }
        let value = gtk::Label::builder()
            .label(text)
            .selectable(true)
            .wrap(true)
            .wrap_mode(gtk::pango::WrapMode::Char)
            .css_classes(["monospace"])
            .build();
        line.append(&value);
        rows.append(&line);
    };
    if let Some(trusted) = &change.trusted {
        row("Trusted", trusted);
        row("Now", &change.presented);
    } else {
        row("SHA-256", &change.presented);
    }
    rows
}
