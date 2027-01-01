//! Adding and changing a machine. Mirrors Views/MachineEditor.swift; the steps are core's `form`.

use crate::model::AppModel;
use adw::prelude::*;
use gtk::{gio, glib, pango};
use std::cell::RefCell;
use std::rc::Rc;
use uuid::Uuid;
use voxl_client_core::address::ServerAddress;
use voxl_client_core::form::{MachineForm, Question, Save};
use voxl_client_core::library::Machine;
use voxl_client_core::probe;
use voxl_client_core::secrets::SecretError;

struct Editor {
    model: Rc<AppModel>,
    original: Option<Machine>,
    form: RefCell<MachineForm>,
    dialog: glib::WeakRef<adw::Dialog>,
    fields: adw::PreferencesGroup,
    address: adw::EntryRow,
    password: adw::PasswordEntryRow,
    name: adw::EntryRow,
    suggestion: gtk::Label,
    problem: gtk::Label,
    spinner: gtk::Spinner,
    cancel: gtk::Button,
    submit: gtk::Button,
}

/// `None` adds a new one.
pub fn present(model: &Rc<AppModel>, parent: &gtk::Widget, machine: Option<Machine>) {
    let existing = machine.as_ref().map(|m| m.id);
    let cancel = gtk::Button::with_label("Cancel");
    let submit = gtk::Button::with_label(if existing.is_some() { "Save" } else { "Add" });
    submit.add_css_class("suggested-action");
    let spinner = gtk::Spinner::new();
    let header = adw::HeaderBar::builder()
        .show_start_title_buttons(false)
        .show_end_title_buttons(false)
        .build();
    header.pack_start(&cancel);
    header.pack_end(&submit);
    header.pack_end(&spinner);

    let address = adw::EntryRow::builder()
        .title("Address")
        .input_purpose(gtk::InputPurpose::Url)
        .activates_default(true)
        .build();
    let password = adw::PasswordEntryRow::builder()
        .title("Password (optional)")
        .activates_default(true)
        .build();
    let name = adw::EntryRow::builder()
        .title("Name")
        .activates_default(true)
        .build();
    let suggestion = gtk::Label::builder()
        .ellipsize(pango::EllipsizeMode::End)
        .max_width_chars(22)
        .css_classes(["dim-label"])
        .build();
    name.add_suffix(&suggestion);
    if let Some(machine) = &machine {
        address.set_text(machine.url.as_str());
        name.set_text(&machine.name.replace('\0', "�"));
    }
    let fields = adw::PreferencesGroup::builder()
        .description("Enter a host name, IP address or sign-in link.")
        .sensitive(existing.is_none())
        .build();
    fields.add(&address);
    fields.add(&password);
    fields.add(&name);
    let problem = gtk::Label::builder()
        .wrap(true)
        .wrap_mode(pango::WrapMode::WordChar)
        .max_width_chars(32)
        .xalign(0.0)
        .css_classes(["error"])
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(20)
        .margin_end(20)
        .margin_top(8)
        .margin_bottom(20)
        .build();
    content.append(&fields);
    content.append(&problem);
    let view = adw::ToolbarView::new();
    view.add_top_bar(&header);
    view.set_content(Some(&content));
    let dialog = adw::Dialog::builder()
        .title(if existing.is_some() {
            "Edit Machine"
        } else {
            "Add Machine"
        })
        .content_width(440)
        .follows_content_size(true)
        .can_close(false)
        .default_widget(&submit)
        .child(&view)
        .build();
    let editor = Rc::new(Editor {
        model: model.clone(),
        original: machine.clone(),
        form: RefCell::new(MachineForm::new(machine)),
        dialog: dialog.downgrade(),
        fields,
        address,
        password,
        name,
        suggestion,
        problem,
        spinner,
        cancel,
        submit,
    });
    editor.refresh();
    for field in [&editor.address, editor.password.upcast_ref(), &editor.name] {
        field.connect_changed(glib::clone!(
            #[weak]
            editor,
            move |_| editor.edited()
        ));
    }
    editor.submit.connect_clicked(glib::clone!(
        #[weak]
        editor,
        move |_| editor.submit()
    ));
    editor.cancel.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));
    // Cancel the probe as soon as Escape or Cancel is pressed, before the closing animation.
    dialog.connect_close_attempt(glib::clone!(
        #[weak]
        editor,
        move |dialog| {
            if editor.cancel.is_sensitive() && editor.form.borrow_mut().cancel() {
                dialog.force_close();
            }
        }
    ));
    if let Some(id) = existing {
        editor.load_password(id);
    } else {
        dialog.set_focus(Some(&editor.address));
    }
    dialog.connect_closed(move |_| {
        editor.form.borrow_mut().cancel();
    });
    dialog.present(Some(parent));
}

impl Editor {
    fn load_password(self: &Rc<Self>, id: Uuid) {
        let secrets = self.model.secrets.clone();
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || secrets.password(id))
                .await
                .unwrap_or_else(|_| Err(SecretError("Couldn’t read the password.".into())));
            let Some(editor) = weak.upgrade() else { return };
            let password = editor.form.borrow_mut().load_password(result);
            editor.password.set_text(&password);
            editor.fields.set_sensitive(true);
            editor.refresh();
            editor.address.grab_focus();
        });
    }

    fn edited(&self) {
        self.form.borrow_mut().edited();
        // Keep a pasted sign-in token out of both the address and its undo history.
        if let Some(parsed) = ServerAddress::parse(&self.address.text())
            && let (Some(password), Some(url)) = (parsed.password, parsed.candidates.first())
        {
            self.address.set_enable_undo(false);
            let invalid = password.chars().any(char::is_control);
            self.address
                .set_text(if invalid { "" } else { url.as_str() });
            self.address.set_enable_undo(true);
            if invalid {
                self.problem
                    .set_text("The sign-in link contains an invalid password.");
                self.problem.set_visible(true);
                return;
            }
            self.password.set_text(&password);
        }
        self.refresh();
    }

    fn refresh(&self) {
        let parsed = ServerAddress::parse(&self.address.text());
        self.suggestion.set_visible(self.name.text().is_empty());
        self.suggestion.set_text(
            parsed
                .as_ref()
                .map_or("Optional", ServerAddress::suggested_name),
        );
        let form = self.form.borrow();
        let busy = form.busy() || !self.fields.is_sensitive();
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        self.submit
            .set_sensitive(!busy && parsed.is_some() && form.question().is_none());
        self.problem.set_text(form.problem().unwrap_or_default());
        self.problem.set_visible(form.problem().is_some());
    }

    fn submit(self: &Rc<Self>) {
        let Some(search) = self.form.borrow_mut().submit(
            &self.address.text(),
            &self.name.text(),
            &self.password.text(),
            async |address| probe::find(address).await.map(|f| (f.url, f.certificate)),
        ) else {
            return;
        };
        self.refresh();
        let task = self.model.runtime().spawn(search);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = task.await;
            let Some(editor) = weak.upgrade() else { return };
            let Ok(result) = result else {
                editor.form.borrow_mut().edited();
                editor.refresh();
                editor
                    .problem
                    .set_text("Couldn’t check the address. Try again.");
                editor.problem.set_visible(true);
                return;
            };
            let mut form = editor.form.borrow_mut();
            if form.question().is_some() {
                return; // A newer probe already asked.
            }
            let save = form.finish(result);
            let question = form.question().cloned();
            drop(form);
            editor.refresh();
            if let Some(save) = save {
                editor.save(save);
            } else if let Some(question) = question {
                editor.ask(question);
            }
        });
    }

    fn ask(self: &Rc<Self>, question: Question) {
        let Some(dialog) = self.dialog.upgrade() else {
            return;
        };
        let alert = prompt(question);
        let weak = Rc::downgrade(self);
        alert.choose(Some(&dialog), gio::Cancellable::NONE, move |answer| {
            let Some(editor) = weak.upgrade() else { return };
            if answer == "confirm" {
                let save = editor.form.borrow_mut().confirm();
                if let Some(save) = save {
                    editor.save(save);
                }
            } else {
                editor.form.borrow_mut().back();
                editor.refresh();
            }
        });
    }

    fn save(self: &Rc<Self>, (mut machine, password): Save) {
        // Another window may have removed or edited this machine while the sheet
        // was open. A new hello, on the other hand, only refreshes its platform.
        if let Some(original) = &self.original {
            let current = self.model.machine(machine.id);
            if !current.as_ref().is_some_and(|m| {
                m.name == original.name
                    && m.url == original.url
                    && m.certificate == original.certificate
            }) {
                self.form.borrow_mut().saved(Err(SecretError(
                    "This machine was changed or removed in another window. Close this editor and check the machine list.".into(),
                )));
                self.refresh();
                return;
            }
            machine.os = current.and_then(|m| m.os);
        }
        // Once the wallet is writing, a dismissal can no longer undo the change.
        if let Some(dialog) = self.dialog.upgrade() {
            dialog.set_focus(gtk::Widget::NONE);
        }
        self.fields.set_sensitive(false);
        self.cancel.set_sensitive(false);
        self.refresh();
        let editor = self.clone();
        self.model.save(machine, password, move |result| {
            let saved = editor.form.borrow_mut().saved(result);
            if let Some(id) = saved {
                let Some(dialog) = editor.dialog.upgrade() else {
                    return;
                };
                // The editor may be in a different window from the saved machine.
                let window = dialog.root().and_downcast::<gtk::Window>();
                dialog.force_close();
                if let Some(window) = window {
                    let _ = WidgetExt::activate_action(
                        &window,
                        "app.show-machine",
                        Some(&id.to_string().to_variant()),
                    );
                }
            } else {
                editor.fields.set_sensitive(true);
                editor.cancel.set_sensitive(true);
                editor.refresh();
                editor.password.grab_focus();
            }
        });
    }
}

fn prompt(question: Question) -> adw::AlertDialog {
    let alert = adw::AlertDialog::new(None, None);
    let (action, first_trust) = match question {
        Question::Unencrypted { host } => {
            alert.set_heading(Some("Connection Isn’t Encrypted"));
            alert.set_body(&format!("Others on the network can read the password and see the screen of “{host}”. Start voxl with --tls to protect it. Tailscale connections are already encrypted."));
            ("Connect Anyway", false)
        }
        Question::Certificate(change) => {
            let host = change.host;
            let prints = gtk::Box::new(gtk::Orientation::Vertical, 8);
            let action = if let Some(trusted) = change.trusted {
                alert.set_heading(Some("Certificate Changed"));
                alert.set_body(&format!("“{host}” no longer has the certificate you trusted. Continue only if you know why it changed."));
                fingerprint(&prints, "Trusted", &trusted);
                fingerprint(&prints, "Now", &change.presented);
                ("Trust New Certificate", false)
            } else {
                alert.set_heading(Some("Trust This Machine?"));
                alert.set_body(&format!("“{host}” uses a certificate it made itself. voxl will remember it and warn you if it changes."));
                fingerprint(&prints, "SHA-256", &change.presented);
                ("Trust", true)
            };
            alert.set_extra_child(Some(&prints));
            action
        }
    };
    alert.add_responses(&[("back", "Back"), ("confirm", action)]);
    alert.set_close_response("back");
    alert.set_default_response(Some(if first_trust { "confirm" } else { "back" }));
    alert.set_response_appearance(
        "confirm",
        if first_trust {
            adw::ResponseAppearance::Suggested
        } else {
            adw::ResponseAppearance::Destructive
        },
    );
    alert
}

fn fingerprint(prints: &gtk::Box, title: &str, value: &str) {
    let heading = gtk::Label::builder()
        .label(title)
        .xalign(0.0)
        .css_classes(["heading"])
        .build();
    // Keep the same bytes on the same lines in both fingerprints.
    let mut fingerprint = value.replace('\0', "�");
    if fingerprint.is_char_boundary(48) {
        fingerprint.insert(48, '\n');
    }
    let text = gtk::Label::builder()
        .label(fingerprint)
        .selectable(true)
        .xalign(0.0)
        .wrap(true)
        .wrap_mode(pango::WrapMode::Char)
        .width_chars(48)
        .max_width_chars(48)
        .css_classes(["monospace", "caption"])
        .build();
    prints.append(&heading);
    prints.append(&text);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use voxl_client_core::library::{Library, MachineStore};
    use voxl_client_core::secrets::MemorySecrets;

    fn until(condition: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !condition() {
            assert!(Instant::now() < end, "timed out");
            glib::MainContext::default().iteration(false);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[ignore = "run only under ./test-desktop.sh"]
    fn editing_cannot_restore_a_machine_removed_in_another_window() {
        let root = std::env::var("VOXL_TEST_ROOT").expect("private desktop");
        assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
        adw::init().unwrap();
        let store = MachineStore::new(std::path::Path::new(&root).join("editor"));
        let id = Uuid::new_v4();
        let mut library = Library::default();
        library.machines.push(Machine {
            id,
            name: "Test".into(),
            url: "http://127.0.0.1:1".parse().unwrap(),
            certificate: None,
            os: None,
        });
        store.save(&library).unwrap();
        let model = AppModel::new(store, Arc::new(MemorySecrets::default()));
        let window = adw::Window::new();
        window.present();
        present(&model, window.upcast_ref(), model.machine(id));
        let dialog = window.visible_dialog().unwrap();
        let submit = dialog
            .default_widget()
            .and_downcast::<gtk::Button>()
            .unwrap();
        until(|| submit.is_sensitive());
        model.remove(id, |result| result.unwrap());
        until(|| model.machine(id).is_none());
        submit.emit_clicked();
        until(|| submit.is_sensitive() || model.machine(id).is_some());
        assert!(model.machine(id).is_none());
        assert_eq!(window.visible_dialog(), Some(dialog));
        window.destroy();
    }
}
