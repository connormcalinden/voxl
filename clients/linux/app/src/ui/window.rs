//! The main window, windows of their own, actions and shortcuts. Mirrors VoxlApp.swift and
//! Window/{MainWindow,TitleBar}.swift.

mod actions;
mod geometry;
mod reveal;
#[cfg(test)]
mod tests;
mod updates;

use super::{editor, files_panel, machine_view, overview, session_settings, switcher, tabs};
use crate::{
    camera::CameraChange,
    mic::MicrophoneChange,
    model::{AppModel, ModelChange},
    secrets,
    session::Session,
    settings,
    tray::Tray,
};
use adw::prelude::*;
use gtk::{gdk, gio, glib};
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
};
use uuid::Uuid;
use voxl_client_core::library::MachineStore;

/// The shortcuts reserved while a machine has the keyboard. Input can activate these
/// detailed action names on the stream widget, without a parameter. Other entry points
/// (tray, switcher, overview) use app.show-machine with a UUID string, app.show for the
/// main window, app.add for its editor and app.overview to open the overview.
pub const SHORTCUTS: &[(&str, &str)] = &[
    ("win.tab-1", "1"),
    ("win.tab-2", "2"),
    ("win.tab-3", "3"),
    ("win.tab-4", "4"),
    ("win.tab-5", "5"),
    ("win.tab-6", "6"),
    ("win.tab-7", "7"),
    ("win.tab-8", "8"),
    ("win.tab-9", "9"),
    ("win.previous-tab", "Left"),
    ("win.next-tab", "Right"),
    ("win.add", "t"),
    ("win.switcher", "k"),
    ("win.overview", "o"),
    ("win.files", "l"),
    ("win.microphone", "m"),
    ("win.camera", "c"),
    ("win.settings", "s"),
    ("win.sharpen", "u"),
    ("win.fullscreen", "f"),
    ("win.expand", "Return"),
    ("win.close-tab", "w"),
    ("win.keyboard", "Escape"),
    ("app.quit", "q"),
];

/// A single main window survives closing to the tray. GApplication forwards a second
/// launch to this same instance, even when none of its windows are mapped.
pub fn activate(app: &adw::Application) {
    if app.has_action("show") {
        app.activate_action("show", None);
        return;
    }
    app.style_manager()
        .set_color_scheme(adw::ColorScheme::PreferDark);
    let model = AppModel::new(MachineStore::new(settings::directory()), secrets::open());
    let windows = Windows::open(app, model);
    app.connect_shutdown(move |_| windows.shutdown());
}

struct Windows {
    model: Rc<AppModel>,
    tray: Tray,
    files: gtk::Widget,
    main: Rc<Window>,
    own: RefCell<HashMap<Uuid, Rc<Window>>>,
}

impl Windows {
    fn open(app: &adw::Application, model: Rc<AppModel>) -> Rc<Self> {
        if settings::reopen_tabs() {
            model.restore();
        } else {
            model.start();
        }
        let main = Window::new(app, &model, None);
        geometry::style(&main.win);
        let windows = Rc::new(Windows {
            main,
            own: RefCell::default(),
            files: files_panel::panel(&model),
            tray: Tray::new(app, &model),
            model,
        });
        windows.place_files(&windows.main);
        windows.install(app);
        windows.main.attach(&windows);
        windows.observe();
        windows.changed(&ModelChange::Library);
        windows.main.present();
        windows
    }

    // One panel and its folder history follow the front window. The panel uses
    // its root to find the right machine when it maps.
    fn place_files(&self, window: &Window) {
        if let Some(old) = self.files.parent().and_downcast::<gtk::Box>() {
            if old == window.row {
                return;
            }
            old.remove(&self.files);
        }
        window.row.append(&self.files);
    }

    fn observe(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.model.changed.connect(move |change| {
            if let Some(windows) = weak.upgrade() {
                windows.changed(change);
            }
        });
        let weak = Rc::downgrade(self);
        self.model.microphone.changed.connect(move |change| {
            let Some(windows) = weak.upgrade() else {
                return;
            };
            windows.refresh_commands();
            if let MicrophoneChange::Problem(reason) = change {
                windows.problem("Microphone Unavailable", reason);
            }
        });
        let weak = Rc::downgrade(self);
        self.model.camera.changed.connect(move |change| {
            let Some(windows) = weak.upgrade() else {
                return;
            };
            windows.refresh_commands();
            if let CameraChange::Problem(reason) = change {
                windows.problem("Camera Unavailable", reason);
            }
        });
    }

    fn problem(&self, title: &str, reason: &str) {
        let front = self
            .own
            .borrow()
            .values()
            .find(|w| w.win.is_active())
            .cloned();
        alert(&front.as_ref().unwrap_or(&self.main).win, title, reason);
    }

    fn changed(self: &Rc<Self>, change: &ModelChange) {
        match change {
            ModelChange::Library => {
                self.sync_windows();
                for s in self.model.tabs().into_iter().chain(self.model.expanded()) {
                    s.view.set_sharpening(settings::sharpening(s.id));
                }
                for window in self.all() {
                    window.refresh_tabs(&self.model);
                    window.refresh_title(&self.model);
                    window.video(&self.model);
                }
            }
            ModelChange::Overview => self.main.video(&self.model),
            ModelChange::Session(id) => {
                if let Some(window) = self.own.borrow().get(id) {
                    window.fit(&self.model);
                    window.refresh_commands(self);
                } else if self.model.selected().is_some_and(|s| s.id == *id) {
                    self.main.fit(&self.model);
                    self.main.refresh_commands(self);
                }
                return;
            }
            ModelChange::Files => {
                for window in self.all() {
                    window.refresh_files(&self.model);
                    window.fit(&self.model);
                }
            }
        }
        self.refresh_commands();
    }

    fn all(&self) -> Vec<Rc<Window>> {
        std::iter::once(self.main.clone())
            .chain(self.own.borrow().values().cloned())
            .collect()
    }

    fn can_show_all(&self) -> bool {
        self.main.win.visible_dialog().is_none() && !self.model.machines().is_empty()
    }

    fn refresh_commands(&self) {
        if let Some(action) = self
            .main
            .win
            .application()
            .and_then(|app| app.lookup_action("overview"))
            .and_downcast::<gio::SimpleAction>()
        {
            action.set_enabled(self.can_show_all());
        }
        for window in self.all() {
            window.refresh_commands(self);
        }
    }

    fn sync_windows(self: &Rc<Self>) {
        let expanded = self.model.expanded();
        let old: Vec<_> = self
            .own
            .borrow()
            .keys()
            .filter(|id| !expanded.iter().any(|s| s.id == **id))
            .copied()
            .collect();
        // Removing the last expanded machine from its editor can leave a
        // hidden main window with no tray icon to bring it back.
        let reopen = old.iter().any(|id| self.model.session(*id).is_none())
            && expanded.is_empty()
            && !self.main.win.is_visible()
            && !self.tray.is_shown();
        for id in old {
            let old = self.own.borrow_mut().remove(&id);
            if let Some(window) = old {
                if self.files.parent().as_ref() == Some(window.row.upcast_ref()) {
                    self.place_files(&self.main);
                }
                window.win.destroy();
            }
        }
        if reopen {
            self.main.present();
        }
        for session in expanded {
            if self.own.borrow().contains_key(&session.id) {
                continue;
            }
            let Some(app) = self.main.win.application() else {
                return;
            };
            let window = Window::new(&app, &self.model, Some(&session));
            window.attach(self);
            self.own.borrow_mut().insert(session.id, window.clone());
            let (width, height) = self.main.win.default_size();
            window.win.set_default_size(width, height);
            window.win.fullscreen();
            window.present();
        }
    }

    fn show(&self, id: Uuid) {
        let own = self.own.borrow().get(&id).cloned();
        if own.is_none() {
            // Select before closing the overview, so the old tab never starts video.
            self.model.select(id);
        }
        self.model.set_showing_all(false);
        own.as_ref().unwrap_or(&self.main).present();
    }

    fn close(&self, window: &Window) {
        if let Some(id) = window.machine {
            // The window manager's Close preserves the main window's selection.
            // Only the explicit Put Back command selects the returning tab.
            self.model.put_back(id);
        } else {
            geometry::save(window);
            window.win.set_visible(false);
            self.model.set_showing_all(false);
            self.model.set_showing_files(false);
        }
        if !self.main.win.is_visible()
            && self.own.borrow().is_empty()
            && !self.tray.is_shown()
            && let Some(app) = self.main.win.application()
        {
            app.quit();
        }
    }

    fn shutdown(&self) {
        if self.main.win.is_visible() {
            geometry::save(&self.main);
        }
        self.model.microphone.stop();
        self.model.camera.stop();
        for s in self.model.tabs().into_iter().chain(self.model.expanded()) {
            s.set_visible(false);
            s.set_previewed(false);
            s.stop();
        }
        for window in self.all() {
            window.win.destroy();
        }
        self.model.finish_saving();
        geometry::flush();
    }
}

struct Window {
    win: adw::ApplicationWindow,
    machine: Option<Uuid>,
    bar: Rc<reveal::Bar>,
    tab_menu: gio::Menu,
    view_menu: gio::Menu,
    display_menu: gio::Menu,
    row: gtk::Box,
    header: adw::HeaderBar,
    fitted: Cell<Option<geometry::Fit>>,
}

impl Window {
    fn new(
        app: &impl IsA<gtk::Application>,
        model: &Rc<AppModel>,
        own: Option<&Rc<Session>>,
    ) -> Rc<Self> {
        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        let tab_menu = gio::Menu::new();
        let view_menu = gio::Menu::new();
        let display_menu = gio::Menu::new();
        view_menu.append(Some(actions::files_label(model)), Some("win.files"));
        let menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main Menu")
            .menu_model(&actions::menu(
                own.is_some(),
                &tab_menu,
                &view_menu,
                &display_menu,
            ))
            .build();
        toolbar.add_top_bar(&header);
        // A zero-height GTK revealer still wins hit testing at y = 0.
        // Once hidden, the bar must let that exact pixel reach the desktop.
        if let Some(top) = header
            .ancestor(gtk::Revealer::static_type())
            .and_downcast::<gtk::Revealer>()
        {
            let update = |top: &gtk::Revealer| {
                top.set_can_target(top.reveals_child() || top.is_child_revealed())
            };
            top.connect_reveal_child_notify(update);
            top.connect_child_revealed_notify(update);
        }
        let win = adw::ApplicationWindow::builder()
            .application(app)
            .title("voxl")
            .width_request(640)
            .height_request(400)
            .content(&toolbar)
            .build();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let switcher = if let Some(session) = own {
            let back = gtk::Button::builder()
                .icon_name("view-restore-symbolic")
                .tooltip_text("Put Back as Tab")
                .action_name("win.expand")
                .build();
            header.set_centering_policy(adw::CenteringPolicy::Strict);
            header.pack_start(&back);
            header.pack_end(&menu);
            row.append(&machine_view::machine(model, session));
            toolbar.set_content(Some(&row));
            None
        } else {
            let switcher = switcher::button(model);
            // Reserve the space the switcher actually uses, even when its name
            // is wider than the window controls on the opposite side.
            header.set_show_start_title_buttons(false);
            header.set_show_end_title_buttons(false);
            let title = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            title.append(&gtk::WindowControls::new(gtk::PackType::Start));
            title.append(&switcher);
            let tabs = tabs::bar(model);
            tabs.set_hexpand(true);
            title.append(&tabs);
            title.append(&menu);
            title.append(&gtk::WindowControls::new(gtk::PackType::End));
            header.set_title_widget(Some(&title));
            row.append(&machine_view::stack(model));
            let content = gtk::Overlay::new();
            content.set_child(Some(&row));
            content.add_overlay(&overview::overlay(model));
            toolbar.set_content(Some(&content));
            Some(switcher)
        };
        row.add_css_class("voxl-frame");
        if let Some(content) = row.first_child() {
            content.add_css_class("voxl-content");
            content.set_overflow(gtk::Overflow::Hidden);
        }
        let fitted = Cell::new(geometry::restore(&win, own.is_some()));
        let bar = reveal::Bar::attach(&win, &toolbar, &menu, switcher.as_ref());
        Rc::new(Self {
            win,
            machine: own.map(|s| s.id),
            bar,
            tab_menu,
            view_menu,
            display_menu,
            row,
            header,
            fitted,
        })
    }

    fn attach(self: &Rc<Self>, windows: &Rc<Windows>) {
        self.install(windows);
        let (this, weak) = (Rc::downgrade(self), Rc::downgrade(windows));
        self.win.connect_is_active_notify(move |win| {
            if win.is_active()
                && let (Some(window), Some(windows)) = (this.upgrade(), weak.upgrade())
            {
                if window.machine.is_some() {
                    windows.model.set_showing_all(false);
                }
                windows.place_files(&window);
            }
        });
        let (this, weak) = (Rc::downgrade(self), Rc::downgrade(windows));
        self.win.connect_close_request(move |_| {
            if let (Some(window), Some(windows)) = (this.upgrade(), weak.upgrade()) {
                windows.close(&window);
            }
            glib::Propagation::Stop
        });
        let update = {
            let (this, model) = (Rc::downgrade(self), Rc::downgrade(&windows.model));
            move || {
                if let (Some(window), Some(model)) = (this.upgrade(), model.upgrade()) {
                    window.video(&model);
                }
            }
        };
        self.win.connect_map({
            let update = update.clone();
            move |_| update()
        });
        self.win.connect_unmap({
            let update = update.clone();
            move |_| update()
        });
        self.win.connect_realize(move |win| {
            if let Some(surface) = win.surface() {
                // A monitor can change resolution with no scale or enter event.
                let resize = update.clone();
                let watch = Rc::new(RefCell::new(None::<geometry::MonitorWatch>));
                // When Wayland removes an output, GDK can emit leave-monitor
                // with a null monitor. The generated signal binding requires one.
                let retarget = glib::closure_local!(
                    move |surface: gdk::Surface, _old: Option<gdk::Monitor>| {
                        let monitor = surface.display().monitor_at_surface(&surface);
                        watch.replace(
                            monitor.map(|m| geometry::MonitorWatch::new(m, resize.clone())),
                        );
                        resize();
                    }
                );
                surface.connect_closure("enter-monitor", false, retarget.clone());
                surface.connect_closure("leave-monitor", false, retarget);
                let scale = update.clone();
                surface.connect_scale_notify(move |_| scale());
            }
            if let Some(surface) = toplevel(win) {
                let update = update.clone();
                surface.connect_state_notify(move |_| update());
            }
        });
        let weak = Rc::downgrade(windows);
        let refresh = move |_: &adw::ApplicationWindow| {
            if let Some(windows) = weak.upgrade() {
                windows.refresh_commands();
            }
        };
        let weak = Rc::downgrade(self);
        let changed = refresh.clone();
        self.win.connect_fullscreened_notify(move |win| {
            if let Some(window) = weak.upgrade() {
                if win.is_fullscreen() {
                    window.row.remove_css_class("voxl-frame");
                } else {
                    window.row.add_css_class("voxl-frame");
                }
            }
            changed(win);
        });
        self.win.connect_visible_notify(refresh.clone());
        self.win.connect_visible_dialog_notify(refresh);
    }

    fn present(&self) {
        self.win.unminimize();
        self.win.present();
    }

    fn session(&self, model: &AppModel) -> Option<Rc<Session>> {
        match self.machine {
            Some(id) => model.session(id),
            None => model.selected(),
        }
    }

    fn refresh_title(&self, model: &AppModel) {
        let name = self.session(model).map(|s| s.machine().name);
        self.win.set_title(Some(name.as_deref().unwrap_or("voxl")));
    }

    fn refresh_files(&self, model: &AppModel) {
        self.view_menu.remove(0);
        self.view_menu
            .prepend(Some(actions::files_label(model)), Some("win.files"));
    }

    /// What the machine in front can show, if there's a choice.
    fn refresh_displays(&self, session: Option<&Session>) {
        let mut items = Vec::new();
        if let Some(s) = session {
            for display in s.display.available() {
                items.push((display.name, display.id.to_string()));
            }
            if s.display.can_match() {
                items.push(("Match This Window".into(), "window".into()));
            }
        }
        if items.len() < 2 {
            items.clear();
        }
        // Replacing an open menu would close it.
        let same = self.display_menu.n_items() as usize == items.len()
            && (0..).zip(&items).all(|(i, (name, target))| {
                self.display_menu
                    .item_attribute_value(i, gio::MENU_ATTRIBUTE_LABEL, None)
                    .and_then(|v| v.get::<String>())
                    .is_some_and(|label| label == name.replace('_', "__"))
                    && self
                        .display_menu
                        .item_attribute_value(i, gio::MENU_ATTRIBUTE_TARGET, None)
                        .and_then(|v| v.get::<String>())
                        .as_ref()
                        == Some(target)
            });
        if !same {
            self.display_menu.remove_all();
            for (name, target) in items {
                self.display_menu.append(
                    Some(&name.replace('_', "__")),
                    Some(&format!("win.display::{target}")),
                );
            }
        }
    }

    fn refresh_tabs(&self, model: &AppModel) {
        self.tab_menu.remove_all();
        for (i, session) in model.tabs().iter().take(9).enumerate() {
            self.tab_menu.append(
                Some(&session.machine().name.replace('_', "__")),
                Some(SHORTCUTS[i].0),
            );
        }
    }

    fn video(&self, model: &AppModel) {
        let visible = self.win.is_mapped()
            && toplevel(&self.win).is_some_and(|surface| {
                !surface
                    .state()
                    .intersects(gdk::ToplevelState::MINIMIZED | gdk::ToplevelState::SUSPENDED)
            });
        if let Some(id) = self.machine {
            if let Some(session) = model.session(id) {
                session.set_visible(visible);
            }
        } else {
            let selected = model.selected().map(|s| s.id);
            for tab in model.tabs() {
                tab.set_visible(visible && !model.is_showing_all() && Some(tab.id) == selected);
            }
        }
        self.fit(model);
    }
}

fn toplevel(win: &adw::ApplicationWindow) -> Option<gdk::Toplevel> {
    win.surface()?.dynamic_cast().ok()
}

fn alert(parent: &adw::ApplicationWindow, title: &str, reason: &str) {
    let dialog = adw::AlertDialog::new(Some(title), Some(reason));
    dialog.add_response("ok", "OK");
    dialog.present(Some(parent));
}
