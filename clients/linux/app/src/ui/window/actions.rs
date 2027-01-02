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
                        if name == "add" && main.win.visible_dialog().is_none() {
                            windows.model.set_showing_all(false);
                            editor::present(&windows.model, main.win.upcast_ref(), None);
                        } else if name == "overview" && windows.can_show_all() {
                            windows.model.set_showing_all(true);
                        }
                    }
                }
            });
            app.add_action(&action);
        }
    }
}

pub(super) fn files_label(model: &AppModel) -> &'static str {
    if model.is_showing_files() {
        "Hide Files"
    } else {
        "Show Files"
    }
}

pub(super) fn menu(
    own: bool,
    tabs: &gio::Menu,
    view: &gio::Menu,
    displays: &gio::Menu,
) -> gio::Menu {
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

    view.append(Some("Use Microphone"), Some("win.microphone"));
    view.append(Some("Use Camera"), Some("win.camera"));
    view.append_submenu(Some("Display"), displays);
    view.append(Some("Capture Keyboard"), Some("win.keyboard"));
    view.append(Some("Sharpen Upscaled Video"), Some("win.sharpen"));
    view.append(Some("Full Screen"), Some("win.fullscreen"));
    view.append(Some("Show Statistics"), Some("win.stats"));
    view.append(Some("Session Settings…"), Some("win.settings"));
    menu.append_section(None, view);

    let window = gio::Menu::new();
    let go = gio::Menu::new();
    if !own {
        go.append(Some("Show Previous Tab"), Some("win.previous-tab"));
        go.append(Some("Show Next Tab"), Some("win.next-tab"));
    }
    go.append_section(None, tabs);
    window.append_submenu(Some("Tabs"), &go);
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
    app.append(Some("Reopen Tabs at Start"), Some("win.reopen"));
    app.append(Some("Hide voxl"), Some("win.hide"));
    app.append(Some("Software Updates…"), Some("win.updates"));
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
        for name in shortcuts.chain([
            "edit",
            "reconnect",
            "remove",
            "tray",
            "reopen",
            "hide",
            "updates",
            "about",
            "stats",
        ]) {
            let action = match name {
                "microphone" | "camera" | "keyboard" | "sharpen" | "fullscreen" | "tray"
                | "reopen" | "stats" => {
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
        // "window" for a display that matches this window, or a display's ID.
        let display = gio::SimpleAction::new_stateful(
            "display",
            Some(glib::VariantTy::STRING),
            &"".to_variant(),
        );
        let (this, weak) = (Rc::downgrade(self), Rc::downgrade(windows));
        display.connect_activate(move |_, target| {
            if let (Some(window), Some(windows)) = (this.upgrade(), weak.upgrade())
                && let Some(session) = window.session(&windows.model)
                && let Some(target) = target.and_then(|v| v.str())
            {
                match target.parse() {
                    Ok(id) => session.display.show(id),
                    Err(_) => session.display.match_window(),
                }
                windows.refresh_commands();
            }
        });
        self.win.add_action(&display);
    }

    pub(super) fn refresh_commands(&self, windows: &Windows) {
        let model = &windows.model;
        let visible = self.win.is_visible();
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
        let current = self.session(model).filter(|_| visible && !overview);
        let session = current.as_deref();
        let count = model.tabs().len();
        for (i, (action, _)) in SHORTCUTS[..9].iter().enumerate() {
            set(&action[4..], i < count, None);
        }
        for name in ["next-tab", "previous-tab"] {
            set(name, visible && main && count > 1, None);
        }
        set("switcher", main, None);
        set("overview", windows.can_show_all(), None);
        set("close-tab", visible && !overview, None);
        for name in ["edit", "reconnect", "remove", "expand"] {
            set(name, session.is_some(), None);
        }
        let mic = model.microphone.user();
        set(
            "microphone",
            session.map_or(mic.is_some(), Session::takes_microphone),
            Some(mic.is_some() && session.is_none_or(|s| Some(s.id) == mic)),
        );
        let camera = model.camera.user();
        set(
            "camera",
            session.map_or(camera.is_some(), Session::takes_camera),
            Some(camera.is_some() && session.is_none_or(|s| Some(s.id) == camera)),
        );
        set("settings", session.is_some(), None);
        set(
            "stats",
            session.is_some(),
            Some(settings::session().show_stats),
        );
        set("display", session.is_some(), None);
        if let Some(action) = self
            .win
            .lookup_action("display")
            .and_downcast::<gio::SimpleAction>()
        {
            let selected = session.map(|s| match s.display.selected() {
                Some(id) => id.to_string(),
                None if s.display.can_match() => "window".into(),
                None => String::new(),
            });
            action.set_state(&selected.unwrap_or_default().to_variant());
        }
        self.refresh_displays(session);
        let keyboard = session.filter(|s| !model.is_showing_all() && s.takes_input());
        set(
            "keyboard",
            keyboard.is_some(),
            Some(keyboard.is_some_and(|s| s.input.keyboard_enabled())),
        );
        set(
            "sharpen",
            session.is_some_and(Session::is_live),
            Some(session.is_some_and(|s| settings::sharpening(s.id))),
        );
        set(
            "files",
            visible
                && !overview
                && (model.is_showing_files() || session.and_then(Session::file_access).is_some()),
            None,
        );
        set("fullscreen", visible, Some(self.win.is_fullscreen()));
        set("tray", true, Some(settings::tray()));
        set("reopen", true, Some(settings::reopen_tabs()));
        set("add", true, None);
        set("hide", visible, None);
        set("updates", visible, None);
        set("about", visible, None);
    }

    fn perform(&self, windows: &Windows, name: &str) {
        let model = &windows.model;
        let parent = self.win.upcast_ref();
        let session = self.session(model).filter(|_| {
            self.win.is_visible() && (self.machine.is_some() || !model.is_showing_all())
        });
        match name {
            "add" => {
                model.set_showing_all(false);
                self.present();
                editor::present(model, parent, None);
            }
            "switcher" => {
                self.present();
                self.bar.open_switcher();
            }
            "overview" => {
                if model.is_showing_all() {
                    let _ = WidgetExt::activate_action(&windows.main.win, "overview.cancel", None);
                } else {
                    windows.main.present();
                    model.set_showing_all(true);
                }
            }
            "previous-tab" | "next-tab" => {
                model.select_offset(if name == "next-tab" { 1 } else { -1 });
                model.set_showing_all(false);
            }
            "close-tab" if self.machine.is_some() || model.tabs().is_empty() => self.win.close(),
            "files" => model.set_showing_files(!model.is_showing_files()),
            "microphone" => match session {
                Some(s) => model.microphone.toggle(&s),
                None => model.microphone.stop(),
            },
            "camera" => match session {
                Some(s) => model.camera.toggle(&s),
                None => model.camera.stop(),
            },
            "stats" => {
                settings::change_session(|s| s.show_stats = !s.show_stats);
                crate::stats::refresh_overlays();
                windows.refresh_commands();
            }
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
            "reopen" => {
                settings::set_reopen_tabs(!settings::reopen_tabs());
                windows.refresh_commands();
            }
            "hide" => {
                for window in windows.all() {
                    if window.win.is_visible() {
                        window.win.minimize();
                    }
                }
            }
            "updates" => updates::present(&self.win),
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
                    "settings" => session_settings::present(model, parent, &s),
                    "edit" => editor::present(model, parent, Some(s.machine())),
                    "remove" => confirm_removal(model, &self.win, s.machine()),
                    "reconnect" => s.retry(),
                    "keyboard" => {
                        s.input.toggle_keyboard();
                        self.refresh_commands(windows);
                    }
                    "sharpen" => {
                        let on = !settings::sharpening(s.id);
                        settings::set_sharpening(s.id, on);
                        s.view.set_sharpening(on);
                        self.refresh_commands(windows);
                    }
                    "expand" if self.machine.is_none() => model.expand(s.id),
                    "expand" => {
                        model.put_back(s.id);
                        windows.show(s.id);
                    }
                    "close-tab" => model.close(s.id),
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
