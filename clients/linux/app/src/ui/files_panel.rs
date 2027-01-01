//! The upload folder of the machine in front. Mirrors Files/FilesPanel.swift.

mod drag;
mod table;

use crate::model::{AppModel, ModelChange};
use crate::session::Session;
use crate::transfers::{Conflict, Destination, RemoteFile, TransfersChange};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use uuid::Uuid;
use voxl_client_core::connection::ConnectionState;
use voxl_client_core::files::{RemoteFolder, RemotePath};
use voxl_client_core::names::LocalName;
use voxl_client_core::protocol::FileAccess;

struct Panel {
    model: Rc<AppModel>,
    root: glib::WeakRef<gtk::Box>,
    title: gtk::Label,
    place: gtk::Label,
    up: gtk::Button,
    refresh: gtk::Button,
    table: table::Table,
    message: gtk::Label,
    cut_short: gtk::Label,
    upload: adw::SplitButton,
    download: gtk::Button,
    notice: gtk::Box,
    folders: RefCell<HashMap<Uuid, String>>,
    showing: RefCell<Option<(Uuid, bool, Option<FileAccess>)>>,
    listener: RefCell<Option<(Rc<Session>, u64)>>,
    loading: RefCell<Option<glib::JoinHandle<()>>>,
    observer: Cell<u64>,
}

fn icon(name: &str, help: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(name)
        .tooltip_text(help)
        .css_classes(["flat"])
        .build()
}

/// A side panel; shows itself when `model.is_showing_files()`.
pub fn panel(model: &Rc<AppModel>) -> gtk::Widget {
    drag::clean_old_folders();
    let root = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .width_request(380)
        .focusable(true)
        .hexpand(false)
        .css_classes(["view"])
        .visible(false)
        .build();
    let title = gtk::Label::builder()
        .hexpand(true)
        .xalign(0.0)
        .max_width_chars(26)
        .css_classes(["heading"])
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    let place = gtk::Label::builder()
        .hexpand(true)
        .xalign(0.0)
        .max_width_chars(26)
        .ellipsize(gtk::pango::EllipsizeMode::Middle)
        .build();
    let close = icon("window-close-symbolic", "Close Files (Escape)");
    let up = icon("go-up-symbolic", "Enclosing Folder (Alt+↑)");
    let refresh = icon("view-refresh-symbolic", "Refresh (F5)");
    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header.add_css_class("toolbar");
    title.set_margin_start(8);
    header.append(&title);
    header.append(&close);
    root.append(&header);

    let path = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    path.add_css_class("toolbar");
    path.append(&up);
    path.append(&place);
    path.append(&refresh);
    root.append(&path);

    let table = table::Table::new();
    let scroll = gtk::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(&table.view)
        .build();
    let message = gtk::Label::builder()
        .wrap(true)
        .justify(gtk::Justification::Center)
        .margin_start(24)
        .margin_end(24)
        .css_classes(["dim-label"])
        .can_target(false)
        .build();
    let contents = gtk::Overlay::new();
    contents.set_child(Some(&scroll));
    contents.add_overlay(&message);
    root.append(&contents);
    let cut_short = gtk::Label::builder()
        .label(format!(
            "Only the first {} files are shown.",
            RemoteFolder::LIMIT
        ))
        .css_classes(["caption", "dim-label"])
        .visible(false)
        .margin_top(4)
        .margin_bottom(4)
        .build();
    root.append(&cut_short);
    root.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
    let notice = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.append(&notice);

    let menu = gio::Menu::new();
    menu.append(Some("Upload Folders…"), Some("files.upload-folders"));
    let upload = adw::SplitButton::builder()
        .label("Upload…")
        .menu_model(&menu)
        .build();
    let download = gtk::Button::builder()
        .label("Download")
        .tooltip_text("Save to Downloads")
        .css_classes(["suggested-action"])
        .build();
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.add_css_class("toolbar");
    footer.append(&upload);
    let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    spacer.set_hexpand(true);
    footer.append(&spacer);
    footer.append(&download);
    root.append(&footer);

    let panel = Rc::new(Panel {
        model: model.clone(),
        root: root.downgrade(),
        title,
        place,
        up,
        refresh,
        table,
        message,
        cut_short,
        upload,
        download,
        notice,
        folders: RefCell::default(),
        showing: RefCell::default(),
        listener: RefCell::default(),
        loading: RefCell::default(),
        observer: Cell::default(),
    });
    panel.table.connect(&panel);
    panel.up.connect_clicked(glib::clone!(
        #[weak]
        panel,
        move |_| panel.go_up()
    ));
    panel.refresh.connect_clicked(glib::clone!(
        #[weak]
        panel,
        move |_| panel.load()
    ));
    panel.download.connect_clicked(glib::clone!(
        #[weak]
        panel,
        move |_| panel.save()
    ));
    panel.upload.connect_clicked(glib::clone!(
        #[weak]
        panel,
        move |_| panel.choose_upload(false)
    ));
    let actions = gio::SimpleActionGroup::new();
    let folders = gio::SimpleAction::new("upload-folders", None);
    folders.connect_activate(glib::clone!(
        #[weak]
        panel,
        move |_, _| panel.choose_upload(true)
    ));
    actions.add_action(&folders);
    root.insert_action_group("files", Some(&actions));
    close.connect_clicked(glib::clone!(
        #[weak]
        model,
        move |_| model.set_showing_files(false)
    ));

    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed(glib::clone!(
        #[weak]
        panel,
        #[upgrade_or]
        glib::Propagation::Proceed,
        move |_, key, _, state| {
            let modifiers = state & gtk::accelerator_get_default_mod_mask();
            match key {
                gdk::Key::Escape if modifiers.is_empty() => panel.model.set_showing_files(false),
                gdk::Key::F5 if modifiers.is_empty() => panel.load(),
                gdk::Key::Up if modifiers == gdk::ModifierType::ALT_MASK => panel.go_up(),
                gdk::Key::Down if modifiers == gdk::ModifierType::ALT_MASK => panel.open(),
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        }
    ));
    root.add_controller(keys);

    panel.observer.set(model.changed.connect(glib::clone!(
        #[weak]
        panel,
        move |change| {
            if *change != ModelChange::Files && !panel.model.is_showing_files() {
                return;
            }
            if let ModelChange::Session(id) = change
                && panel.session().is_none_or(|s| s.id != *id)
            {
                return;
            }
            panel.update();
        }
    )));
    root.connect_unmap(glib::clone!(
        #[weak]
        panel,
        move |_| panel.stop()
    ));
    root.connect_map(glib::clone!(
        #[strong]
        panel,
        move |root| {
            panel.update();
            root.grab_focus();
        }
    ));
    panel.update();
    root.upcast()
}

impl Panel {
    fn session(&self) -> Option<Rc<Session>> {
        let root = self.root.upgrade()?.root();
        self.model
            .expanded()
            .into_iter()
            .find(|s| root.is_some() && s.view.widget().root() == root)
            .or_else(|| self.model.selected())
    }

    fn folder(&self, session: &Session) -> String {
        self.folders
            .borrow()
            .get(&session.id)
            .cloned()
            .or_else(|| session.file_access().map(|a| a.folder))
            .unwrap_or_default()
    }

    fn stop(&self) {
        if let Some(task) = self.loading.take() {
            task.abort();
        }
        if let Some((s, id)) = self.listener.take() {
            s.transfers.changed.disconnect(id);
        }
        self.showing.take();
        self.table.clear();
        self.cut_short.set_visible(false);
        if let Some(old) = self.notice.first_child() {
            self.notice.remove(&old);
        }
    }

    fn update(self: &Rc<Self>) {
        let Some(root) = self.root.upgrade() else {
            return;
        };
        if !self.model.is_showing_files()
            && root.is_mapped()
            && (root.has_focus() || root.focus_child().is_some())
            && let Some(session) = self.session()
            && session.view.widget().is_mapped()
        {
            session.view.widget().grab_focus();
        }
        root.set_visible(self.model.is_showing_files());
        if !root.is_mapped() {
            return;
        }
        let session = self.session();
        let state = session.as_ref().map(|s| {
            (
                s.id,
                s.state() == ConnectionState::Connected,
                s.file_access(),
            )
        });
        let title = session.as_ref().map_or_else(
            || "Files".into(),
            |s| format!("Files on {}", s.machine().name),
        );
        self.title.set_label(&title);
        if state.is_some() && state == *self.showing.borrow() {
            return;
        }
        self.stop();
        self.showing.replace(state);
        let access = session
            .as_ref()
            .and_then(|s| s.file_access())
            .unwrap_or_default();
        let enabled = access.upload || access.download;
        self.upload.set_sensitive(access.upload);
        self.refresh.set_sensitive(enabled);
        self.download.set_sensitive(false);
        self.up.set_sensitive(false);
        self.place.set_label("");
        let Some(session) = session else {
            return self.message.set_label("No machine is open.");
        };
        // A download has its own connection. Keep its cancel button or failure
        // visible while the desktop reconnects or waits for credentials.
        self.notice
            .append(&super::notices::downloads(&session.transfers));
        if session.state() != ConnectionState::Connected {
            return self
                .message
                .set_label(&format!("“{}” isn’t connected.", session.machine().name));
        }
        if !enabled {
            return self
                .message
                .set_label("File transfer is turned off on this machine.");
        }
        self.upload.set_tooltip_text(Some(&format!(
            "Upload to “{}”",
            RemotePath::title(&access.folder)
        )));
        let id = session.transfers.changed.connect(glib::clone!(
            #[weak(rename_to = panel)]
            self,
            move |change| {
                if *change == TransfersChange::Done {
                    panel.load();
                }
            }
        ));
        self.listener.replace(Some((session, id)));
        self.go(None);
    }

    fn go(self: &Rc<Self>, folder: Option<String>) {
        let Some(s) = self.session() else { return };
        if let Some(folder) = folder {
            self.folders.borrow_mut().insert(s.id, folder);
            if let Some(root) = self.root.upgrade() {
                root.grab_focus();
            }
        }
        let folder = self.folder(&s);
        self.place.set_label(&RemotePath::title(&folder));
        self.up.set_sensitive(!folder.is_empty());
        self.table.clear();
        self.download.set_sensitive(false);
        self.cut_short.set_visible(false);
        self.message.set_label("Loading…");
        self.load();
    }

    fn go_up(self: &Rc<Self>) {
        if self.up.is_sensitive()
            && let Some(s) = self.session()
        {
            self.go(Some(RemotePath::parent(&self.folder(&s))));
        }
    }

    /// Navigation, a new upload or hiding the panel supersedes any pending answer.
    fn load(self: &Rc<Self>) {
        if !self.refresh.is_sensitive() {
            return;
        }
        let Some(session) = self.session() else {
            return;
        };
        let folder = self.folder(&session);
        if let Some(task) = self.loading.take() {
            task.abort();
        }
        let weak = Rc::downgrade(self);
        self.loading
            .replace(Some(glib::spawn_future_local(async move {
                loop {
                    let result = session.transfers.list(&folder).await;
                    {
                        let Some(panel) = weak.upgrade() else { return };
                        match result {
                            Ok(contents) => {
                                panel.message.set_label(if contents.files.is_empty() {
                                    "No files here."
                                } else {
                                    ""
                                });
                                panel.cut_short.set_visible(contents.is_cut_short);
                                let has_files = !contents.files.is_empty();
                                panel.table.fill(contents.files);
                                panel.update_download();
                                // Keep the keyboard in the table after changing folders,
                                // unless the user went elsewhere while it was loading.
                                if has_files
                                    && panel.root.upgrade().is_some_and(|root| root.is_focus())
                                {
                                    panel.table.view.grab_focus();
                                }
                            }
                            Err(why) => {
                                // Clearing a focused row would move Return to Upload.
                                if (panel.table.view.has_focus()
                                    || panel.table.view.focus_child().is_some()
                                    || panel.download.has_focus())
                                    && let Some(root) = panel.root.upgrade()
                                {
                                    root.grab_focus();
                                }
                                panel.table.clear();
                                panel.download.set_sensitive(false);
                                panel.cut_short.set_visible(false);
                                panel
                                    .message
                                    .set_label(&format!("This folder can’t be shown. {why}"));
                            }
                        }
                    }
                    glib::timeout_future_seconds(3).await;
                }
            })));
    }

    fn can_download(&self) -> bool {
        self.session()
            .and_then(|s| s.file_access())
            .is_some_and(|a| a.download)
    }

    fn update_download(&self) {
        self.download
            .set_sensitive(self.can_download() && self.table.has_selection());
    }

    fn open(self: &Rc<Self>) {
        if let [file] = &self.table.chosen()[..]
            && file.is_folder
        {
            if let Some(s) = self.session() {
                self.go(Some(RemotePath::join(&self.folder(&s), &file.name)));
            }
        } else {
            self.save();
        }
    }

    fn window(&self) -> Option<gtk::Window> {
        self.root.upgrade()?.root()?.downcast().ok()
    }

    fn choose_upload(&self, folders: bool) {
        let (Some(session), Some(window)) = (self.session(), self.window()) else {
            return;
        };
        if !session.file_access().is_some_and(|a| a.upload) {
            return;
        }
        let Some(current) = session.transfers.still_connected() else {
            return;
        };
        let session = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            let dialog = gtk::FileDialog::builder()
                .accept_label("Upload")
                .title(if folders {
                    "Upload Folders"
                } else {
                    "Upload Files"
                })
                .build();
            let files = if folders {
                dialog.select_multiple_folders_future(Some(&window)).await
            } else {
                dialog.open_multiple_future(Some(&window)).await
            };
            let Some(session) = session.upgrade().filter(|_| current()) else {
                return;
            };
            let files = match files {
                Ok(files) => files,
                Err(e)
                    if e.matches(gtk::DialogError::Dismissed)
                        || e.matches(gtk::DialogError::Cancelled) =>
                {
                    return;
                }
                Err(e) => return problem(&window, &e.to_string()),
            };
            let paths = files
                .iter::<gio::File>()
                .map(|f| f.ok()?.path())
                .collect::<Option<Vec<_>>>();
            let Some(paths) = paths else {
                return problem(&window, "Choose files on this computer.");
            };
            if !paths.is_empty() && session.file_access().is_some_and(|a| a.upload) {
                session.transfers.upload(paths, None);
            }
        });
    }

    fn save(&self) {
        if !self.can_download() {
            return;
        }
        let (Some(session), Some(window)) = (self.session(), self.window()) else {
            return;
        };
        let folder = self.folder(&session);
        let files = self.table.chosen();
        if files.is_empty() {
            return;
        }
        let Some(current) = session.transfers.still_connected() else {
            return;
        };
        let session = Rc::downgrade(&session);
        glib::spawn_future_local(async move {
            let Ok(Ok(downloads)) = gio::spawn_blocking(|| {
                let path = glib::user_special_dir(glib::UserDirectory::Downloads)
                    .unwrap_or_else(|| glib::home_dir().join("Downloads"));
                std::fs::create_dir_all(&path).map(|_| path)
            })
            .await
            else {
                return problem(&window, "Downloads isn’t available on this computer.");
            };
            for file in files {
                if !current() {
                    break;
                }
                let mut to = Destination::new(&downloads, saved_name(&file), Conflict::KeepBoth);
                let check = to.clone();
                if let Ok(true) = gio::spawn_blocking(move || check.is_taken()).await {
                    let Some(choice) = ask(&window, &to.name).await else {
                        continue;
                    };
                    to.conflict = choice;
                }
                let session = session.clone();
                let current = current.clone();
                let folder = folder.clone();
                glib::spawn_future_local(async move {
                    if let Some(session) = session.upgrade()
                        && current()
                        && session.file_access().is_some_and(|a| a.download)
                    {
                        let _ = session.transfers.download(file, folder, to).await;
                    }
                });
            }
        });
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.model.changed.disconnect(self.observer.get());
        self.stop();
    }
}

fn saved_name(file: &RemoteFile) -> String {
    if file.is_folder {
        LocalName::zip(&file.name)
    } else {
        LocalName::clean(&file.name)
    }
}

fn problem(window: &gtk::Window, why: &str) {
    let dialog = adw::AlertDialog::new(Some("File Transfer"), Some(why));
    dialog.add_response("ok", "OK");
    dialog.present(Some(window));
}

async fn ask(window: &gtk::Window, name: &str) -> Option<Conflict> {
    let dialog = adw::AlertDialog::new(
        Some(&format!("“{name}” is already in Downloads.")),
        Some("Replacing it can’t be undone."),
    );
    dialog.add_responses(&[
        ("cancel", "Cancel"),
        ("replace", "Replace"),
        ("both", "Keep Both"),
    ]);
    dialog.set_close_response("cancel");
    dialog.set_default_response(Some("both"));
    dialog.set_response_appearance("replace", adw::ResponseAppearance::Destructive);
    match dialog.choose_future(Some(window)).await.as_str() {
        "both" => Some(Conflict::KeepBoth),
        "replace" => Some(Conflict::Replace),
        _ => None,
    }
}
