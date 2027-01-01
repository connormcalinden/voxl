//! The application actions also work when all windows are hidden. Window actions
//! always address the machine in that particular window.
use super::*;
use voxl_client_core::library::Machine;

impl Windows {
    pub(super) fn install(self: &Rc<Self>, app: &adw::Application) {
        for (action, key) in SHORTCUTS {
            app.set_accels_for_action(action, &[&format!("<Control><Alt>{key}")]);
        }
        for name in ["show", "show-machine", "add", "overview", "quit"] {
            let parameter = (name == "show-machine").then_some(glib::VariantTy::STRING);
            let action = gio::SimpleAction::new(name, parameter);
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, value| {
                let Some(windows) = weak.upgrade() else {
                    return;
                };
                let main = &windows.main;
                match name {
                    "quit" => {
                        if let Some(app) = main.win.application() {
                            app.quit();
                        }
                    }
                    "show-machine" => {
                        if let Some(id) = value.and_then(|v| v.str()).and_then(|s| s.parse().ok()) {
                            windows.show(id);
                        }
                    }
                    _ => {
                        main.present();
                        if name == "add" {
                            windows.model.set_showing_all(false);
                            editor::present(&windows.model, main.win.upcast_ref(), None);
                        } else if name == "overview" && !windows.model.machines().is_empty() {
                            windows.model.set_showing_all(true);
                        }
                    }
                }
            });
            app.add_action(&action);
        }
    }
}

pub(super) fn menu(own: bool, tabs: &gio::Menu) -> gio::Menu {
    let menu = gio::Menu::new();
    let machines = gio::Menu::new();
    machines.append(Some("Add Machine…"), Some("win.add"));
    if !own {
        machines.append(Some("Switch Machine…"), Some("win.switcher"));
    }
    machines.append(Some("Show All Machines"), Some("win.overview"));
    let manage = gio::Menu::new();
    manage.append(Some("Edit Machine…"), Some("win.edit"));
    manage.append(Some("Reconnect"), Some("win.reconnect"));
    manage.append(Some("Remove Machine…"), Some("win.remove"));
    machines.append_submenu(Some("Machine"), &manage);
    menu.append_section(None, &machines);

    let view = gio::Menu::new();
    view.append(Some("Show Files"), Some("win.files"));
    view.append(Some("Use Microphone"), Some("win.microphone"));
    view.append(Some("Capture Keyboard"), Some("win.keyboard"));
    view.append(Some("Sharpen Upscaled Video"), Some("win.sharpen"));
    view.append(Some("Full Screen"), Some("win.fullscreen"));
    menu.append_section(None, &view);

    let window = gio::Menu::new();
    if !own {
        let go = gio::Menu::new();
        go.append(Some("Show Previous Tab"), Some("win.previous-tab"));
        go.append(Some("Show Next Tab"), Some("win.next-tab"));
        go.append_section(None, tabs);
        window.append_submenu(Some("Tabs"), &go);
    }
    window.append(
        Some(if own {
            "Put Back as Tab"
        } else {
            "Move to New Window"
        }),
        Some("win.expand"),
    );
    window.append(
        Some(if own { "Close Window" } else { "Close Tab" }),
        Some("win.close-tab"),
    );
    menu.append_section(None, &window);

    let app = gio::Menu::new();
    app.append(Some("Show in System Tray"), Some("win.tray"));
    app.append(Some("About voxl"), Some("win.about"));
    app.append(Some("Quit voxl"), Some("app.quit"));
    menu.append_section(None, &app);
    menu
}

impl Window {
    pub(super) fn install(self: &Rc<Self>, windows: &Rc<Windows>) {
        let shortcuts = SHORTCUTS
            .iter()
            .filter_map(|(name, _)| name.strip_prefix("win."));
        for name in shortcuts.chain(["edit", "reconnect", "remove", "tray", "about"]) {
            let action = match name {
                "files" | "microphone" | "keyboard" | "sharpen" | "fullscreen" | "tray" => {
                    gio::SimpleAction::new_stateful(name, None, &false.to_variant())
                }
                _ => gio::SimpleAction::new(name, None),
            };
            let (this, weak) = (Rc::downgrade(self), Rc::downgrade(windows));
            action.connect_activate(move |_, _| {
                if let (Some(window), Some(windows)) = (this.upgrade(), weak.upgrade()) {
                    window.perform(&windows, name);
                }
            });
            self.win.add_action(&action);
        }
        let (this, weak) = (Rc::downgrade(self), Rc::downgrade(windows));
        self.win.connect_visible_dialog_notify(move |_| {
            if let (Some(window), Some(windows)) = (this.upgrade(), weak.upgrade()) {
                window.refresh_commands(&windows.model);
            }
        });
    }

    pub(super) fn refresh_commands(&self, model: &AppModel) {
        let free = self.win.visible_dialog().is_none();
        let set = |name: &str, enabled, checked: Option<bool>| {
            let Some(action) = self
                .win
                .lookup_action(name)
                .and_downcast::<gio::SimpleAction>()
            else {
                return;
            };
            action.set_enabled(free && enabled);
            if let Some(on) = checked {
                action.set_state(&on.to_variant());
            }
        };
        let main = self.machine.is_none();
        let overview = main && model.is_showing_all();
        let current = self.session(model).filter(|_| !overview);
        let session = current.as_deref();
        let count = model.tabs().len();
        for (i, (action, _)) in SHORTCUTS[..9].iter().enumerate() {
            set(&action[4..], i < count, None);
        }
        for name in ["next-tab", "previous-tab"] {
            set(name, main && count > 1, None);
        }
        set("switcher", main, None);
        set("overview", !model.machines().is_empty(), None);
        for name in ["edit", "reconnect", "remove", "expand", "close-tab"] {
            set(name, session.is_some(), None);
        }
        let mic = model.microphone.user();
        set(
            "microphone",
            session.map_or(mic.is_some(), Session::takes_microphone),
            Some(mic.is_some() && session.is_none_or(|s| Some(s.id) == mic)),
        );
        set(
            "keyboard",
            !model.is_showing_all() && session.is_some_and(Session::takes_input),
            Some(session.is_some_and(|s| s.input.keyboard_enabled())),
        );
        set(
            "sharpen",
            session.is_some_and(Session::is_live),
            Some(session.is_some_and(|s| settings::sharpening(s.id))),
        );
        set(
            "files",
            !overview
                && (model.is_showing_files() || session.and_then(Session::file_access).is_some()),
            Some(model.is_showing_files()),
        );
        set("fullscreen", true, Some(self.win.is_fullscreen()));
        set("tray", true, Some(settings::tray()));
        set("add", true, None);
        set("about", true, None);
    }

    fn perform(&self, windows: &Windows, name: &str) {
        let model = &windows.model;
        let parent = self.win.upcast_ref();
        let session = self
            .session(model)
            .filter(|_| self.machine.is_some() || !model.is_showing_all());
        match name {
            "add" => {
                model.set_showing_all(false);
                windows.main.present();
                editor::present(model, windows.main.win.upcast_ref(), None);
            }
            "switcher" => {
                self.bar.show();
                if let Some(button) = self
                    .switcher
                    .as_ref()
                    .and_then(|w| w.downcast_ref::<gtk::MenuButton>())
                {
                    button.popup();
                }
            }
            "overview" => {
                windows.main.present();
                model.set_showing_all(!model.is_showing_all());
            }
            "previous-tab" | "next-tab" => {
                model.select_offset(if name == "next-tab" { 1 } else { -1 });
                model.set_showing_all(false);
            }
            "files" => model.set_showing_files(!model.is_showing_files()),
            "microphone" => match session {
                Some(s) => model.microphone.toggle(&s),
                None => model.microphone.stop(),
            },
            "fullscreen" => {
                if self.win.is_fullscreen() {
                    self.win.unfullscreen();
                } else {
                    self.win.fullscreen();
                }
            }
            "tray" => {
                settings::set_tray(!settings::tray());
                windows.tray.apply();
                windows.refresh_commands();
            }
            "about" => adw::AboutDialog::builder()
                .application_name("voxl")
                .application_icon(crate::APP_ID)
                .version(env!("CARGO_PKG_VERSION"))
                .build()
                .present(Some(&self.win)),
            _ if name.starts_with("tab-") => {
                if let Some(i) = SHORTCUTS
                    .iter()
                    .position(|(action, _)| action.strip_prefix("win.") == Some(name))
                    && let Some(s) = model.tabs().get(i)
                {
                    windows.show(s.id);
                }
            }
            _ => {
                let Some(s) = session else { return };
                match name {
                    "edit" => editor::present(model, parent, Some(s.machine())),
                    "remove" => confirm_removal(model, &self.win, s.machine()),
                    "reconnect" => s.retry(),
                    "keyboard" => {
                        s.input.toggle_keyboard();
                        self.refresh_commands(model);
                    }
                    "sharpen" => {
                        let on = !settings::sharpening(s.id);
                        settings::set_sharpening(s.id, on);
                        s.view.set_sharpening(on);
                        self.refresh_commands(model);
                    }
                    "expand" if self.machine.is_none() => model.expand(s.id),
                    "close-tab" if self.machine.is_none() && model.tabs().len() > 1 => {
                        model.close(s.id)
                    }
                    "close-tab" | "expand" => self.win.close(),
                    _ => {}
                }
            }
        }
    }
}

fn confirm_removal(model: &Rc<AppModel>, win: &adw::ApplicationWindow, machine: Machine) {
    let dialog = adw::AlertDialog::new(
        Some(&format!("Remove “{}”?", machine.name)),
        Some("Its address and password will be deleted from this computer."),
    );
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
    dialog.set_default_response(Some("cancel"));
    dialog.set_close_response("cancel");
    let (weak, parent) = (Rc::downgrade(model), win.downgrade());
    dialog.connect_response(Some("remove"), move |_, _| {
        let Some(model) = weak.upgrade() else { return };
        let parent = parent.clone();
        let title = format!("“{}” Wasn’t Removed", machine.name);
        model.remove(machine.id, move |result| {
            if let Err(error) = result
                && let Some(parent) = parent.upgrade()
            {
                alert(&parent, &title, &error.to_string());
            }
        });
    });
    dialog.present(Some(win));
}
