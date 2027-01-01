//! The tray icon with every machine's status. Mirrors MenuBar/MenuBarIcon.swift.

mod image;
#[cfg(test)]
mod tests;

use crate::model::{AppModel, ModelChange};
use adw::prelude::*;
use gtk::{gio, glib};
use ksni::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;
use voxl_client_core::{connection::ConnectionState, library::Machine, probe};

/// All access to the model and the application stays on the GTK thread.
pub struct Tray {
    state: Rc<State>,
    watcher: RefCell<Option<gio::WatcherId>>,
    library: u64,
    microphone: u64,
    camera: u64,
    overview: Option<glib::SignalHandlerId>,
}

struct State {
    model: Weak<AppModel>,
    app: glib::WeakRef<adw::Application>,
    panel: RefCell<Option<Panel>>,
}

impl Tray {
    pub fn new(app: &adw::Application, model: &Rc<AppModel>) -> Self {
        let state = Rc::new(State {
            model: Rc::downgrade(model),
            app: app.downgrade(),
            panel: RefCell::default(),
        });
        let weak = Rc::downgrade(&state);
        let library = model.changed.connect(move |change| {
            if let Some(state) = weak.upgrade() {
                match change {
                    ModelChange::Library => state.refresh(None),
                    ModelChange::Session(id) => state.refresh(Some(*id)),
                    _ => (),
                }
            }
        });
        let weak = Rc::downgrade(&state);
        let microphone = model.microphone.changed.connect(move |_| {
            if let Some(state) = weak.upgrade() {
                state.refresh(None);
            }
        });
        let weak = Rc::downgrade(&state);
        let camera = model.camera.changed.connect(move |_| {
            if let Some(state) = weak.upgrade() {
                state.refresh(None);
            }
        });
        // Opening a sheet can disable Show All Machines without a model change.
        let weak = Rc::downgrade(&state);
        let overview = app.connect_action_enabled_changed(Some("overview"), move |_, _, _| {
            if let Some(state) = weak.upgrade() {
                state.refresh(None);
            }
        });
        let tray = Self {
            library,
            microphone,
            camera,
            overview: Some(overview),
            state,
            watcher: RefCell::default(),
        };
        tray.apply();
        tray
    }

    /// Registration can fail, or there might be no panel at all.
    pub fn is_shown(&self) -> bool {
        self.state.is_shown()
    }

    pub fn apply(&self) {
        if !crate::settings::tray() {
            if self.watcher.borrow().is_some() {
                self.stop();
                self.state.reopen_if_hidden();
            }
            return;
        }
        if self.watcher.borrow().is_none()
            && let Some(bus) = self
                .state
                .app
                .upgrade()
                .and_then(|app| app.dbus_connection())
        {
            self.watch(&bus);
        }
    }

    fn watch(&self, bus: &gio::DBusConnection) {
        // Start afresh with each panel. ksni's watcher_online comes *before*
        // re-registration, too early to let the last window close to the tray.
        let appeared = Rc::downgrade(&self.state);
        let vanished = appeared.clone();
        self.watcher.replace(Some(gio::bus_watch_name_on_connection(
            bus,
            "org.kde.StatusNotifierWatcher",
            gio::BusNameWatcherFlags::NONE,
            move |_, _, _| {
                if let Some(state) = appeared.upgrade() {
                    state.start();
                }
            },
            move |_, _| {
                if let Some(state) = vanished.upgrade()
                    && state.panel.take().is_some()
                {
                    // Give a restarting panel time to come back. Don't leave
                    // voxl hidden indefinitely if the tray was removed.
                    let weak = vanished.clone();
                    glib::timeout_add_seconds_local_once(3, move || {
                        if let Some(state) = weak.upgrade() {
                            state.reopen_if_hidden();
                        }
                    });
                }
            },
        )));
    }

    fn stop(&self) {
        if let Some(watcher) = self.watcher.take() {
            gio::bus_unwatch_name(watcher);
        }
        self.state.panel.take();
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.stop();
        if let Some(model) = self.state.model.upgrade() {
            model.changed.disconnect(self.library);
            model.microphone.changed.disconnect(self.microphone);
            model.camera.changed.disconnect(self.camera);
        }
        if let (Some(app), Some(listener)) = (self.state.app.upgrade(), self.overview.take()) {
            app.disconnect(listener);
        }
    }
}

struct Panel {
    menu: watch::Sender<Menu>,
    shown: Arc<AtomicBool>,
    clicks: glib::JoinHandle<()>,
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.clicks.abort();
        // Dropping the menu sender also shuts down the icon.
    }
}

impl State {
    fn is_shown(&self) -> bool {
        self.panel
            .borrow()
            .as_ref()
            .is_some_and(|p| p.shown.load(Ordering::Acquire))
    }

    fn reopen_if_hidden(&self) {
        if !self.is_shown()
            && let Some(app) = self.app.upgrade()
        {
            let windows = app.windows();
            if !windows.is_empty() && !windows.iter().any(|w| w.is_visible()) {
                app.activate_action("show", None);
            }
        }
    }

    fn start(self: &Rc<Self>) {
        let Some(model) = self.model.upgrade() else {
            return;
        };
        let (menu, updates) = watch::channel(Menu::read(&model, &self.app));
        let (actions, events) = async_channel::unbounded();
        let shown = Arc::new(AtomicBool::new(false));
        model
            .runtime()
            .spawn(serve(updates, actions, shown.clone()));
        let weak = Rc::downgrade(self);
        let clicks = glib::spawn_future_local(async move {
            while let Ok((action, token)) = events.recv().await {
                let Some(state) = weak.upgrade() else { break };
                state.click(action, token);
            }
        });
        self.panel.replace(Some(Panel {
            menu,
            shown,
            clicks,
        }));
    }

    fn refresh(&self, session: Option<Uuid>) {
        let panel = self.panel.borrow();
        let (Some(panel), Some(model)) = (panel.as_ref(), self.model.upgrade()) else {
            return;
        };
        // A session can report a new picture without changing its connection.
        if let Some(id) = session {
            let status = model.session(id).map(|s| Status::of(&s.state()));
            if panel
                .menu
                .borrow()
                .machines
                .iter()
                .any(|(m, old)| m.id == id && *old == status)
            {
                return;
            }
        }
        panel.menu.send_replace(Menu::read(&model, &self.app));
    }

    fn click(&self, action: Action, token: Option<String>) {
        let (Some(app), Some(model)) = (self.app.upgrade(), self.model.upgrade()) else {
            return;
        };
        if let Some(token) = token
            && !matches!(
                action,
                Action::StopMicrophone | Action::StopCamera | Action::Quit
            )
            && let Some(display) =
                gtk::gdk::Display::default().and_downcast::<gdk_wayland::WaylandDisplay>()
        {
            display.set_startup_notification_id(&token);
        }
        match action {
            Action::Machine(id) => {
                app.activate_action("show-machine", Some(&id.to_string().to_variant()))
            }
            Action::Show => app.activate_action("show", None),
            Action::Overview => app.activate_action("overview", None),
            Action::Add => app.activate_action("add", None),
            Action::Quit => app.activate_action("quit", None),
            Action::StopMicrophone => model.microphone.stop(),
            Action::StopCamera => model.camera.stop(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Machine(Uuid),
    Add,
    Overview,
    Show,
    StopMicrophone,
    StopCamera,
    Quit,
}

#[derive(Clone)]
struct Menu {
    /// Only open machines have a connection status.
    machines: Vec<(Machine, Option<Status>)>,
    microphone: bool,
    camera: bool,
    overview: bool,
}

impl Menu {
    fn closed(&self, id: Uuid) -> Option<&Machine> {
        self.machines
            .iter()
            .find(|(m, s)| m.id == id && s.is_none())
            .map(|(m, _)| m)
    }

    fn read(model: &AppModel, app: &glib::WeakRef<adw::Application>) -> Self {
        let machines = model
            .machines()
            .into_iter()
            .map(|m| {
                let status = model.session(m.id).map(|s| Status::of(&s.state()));
                (m, status)
            })
            .collect();
        Self {
            machines,
            microphone: model.microphone.user().is_some(),
            camera: model.camera.user().is_some(),
            overview: app
                .upgrade()
                .is_some_and(|app| app.is_action_enabled("overview")),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Status(&'static str, image::Dot);

impl Status {
    fn of(state: &ConnectionState) -> Self {
        use ConnectionState::*;
        use image::Dot::*;
        match state {
            Disconnected => Self("Not Connected", Grey),
            Connecting => Self("Connecting…", Yellow),
            Connected => Self("Connected", Green),
            Reconnecting => Self("Reconnecting…", Yellow),
            Unreachable => Self("Not Responding", Grey),
            NotRunning => Self("voxl Not Running", Grey),
            WrongPassword => Self("Password Needed", Orange),
            UnknownCertificate(_) => Self("Certificate Changed", Orange),
            PasswordUnavailable(_) => Self("Password Unavailable", Orange),
            Refused(_) => Self("Connection Refused", Orange),
        }
    }
}

type Click = (Action, Option<String>);
type Answer = (Uuid, tokio::task::Id, Status);

struct Check {
    task: tokio::task::JoinHandle<()>,
    status: Status,
}

impl Drop for Check {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Icon {
    menu: Menu,
    actions: async_channel::Sender<Click>,
    answers: mpsc::UnboundedSender<Answer>,
    checks: HashMap<Uuid, Check>,
}

async fn serve(
    mut updates: watch::Receiver<Menu>,
    actions: async_channel::Sender<Click>,
    shown: Arc<AtomicBool>,
) {
    let (answers, mut results) = mpsc::unbounded_channel();
    let icon = Icon {
        menu: updates.borrow_and_update().clone(),
        actions,
        answers,
        checks: HashMap::new(),
    };
    let handle = match icon.spawn().await {
        Ok(handle) => handle,
        Err(e) => {
            log::warn!("Couldn't register the tray icon: {e}");
            return;
        }
    };
    shown.store(true, Ordering::Release);
    loop {
        let updated = tokio::select! {
            change = updates.changed() => {
                if change.is_err() { break }
                let menu = updates.borrow_and_update().clone();
                handle.update(move |icon| icon.update(menu)).await
            }
            answer = results.recv() => {
                let Some(answer) = answer else { break };
                handle.update(move |icon| icon.answered(answer)).await
            }
        };
        if updated.is_none() {
            break;
        }
    }
    shown.store(false, Ordering::Release);
    handle.shutdown().await;
}

impl Icon {
    fn update(&mut self, menu: Menu) {
        // Opening, removing or editing a machine invalidates its old answer.
        self.checks.retain(|id, _| {
            menu.closed(*id)
                .is_some_and(|m| self.menu.closed(*id) == Some(m))
        });
        self.menu = menu;
    }

    fn answered(&mut self, (id, task, status): Answer) {
        if let Some(check) = self.checks.get_mut(&id)
            && check.task.id() == task
        {
            check.status = status;
        }
    }

    fn item(label: &str, action: Action) -> StandardItem<Self> {
        StandardItem {
            label: label.replace('_', "__"),
            activate: Box::new(move |icon: &mut Self| {
                icon.checks.clear();
                let _ = icon
                    .actions
                    .try_send((action, ksni::current_xdg_activation_token()));
            }),
            ..Default::default()
        }
    }
}

impl ksni::Tray for Icon {
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        crate::APP_ID.into()
    }
    fn title(&self) -> String {
        "voxl Client".into()
    }
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        image::screens()
    }
    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.title(),
            ..Default::default()
        }
    }

    fn watcher_offline(&self, _: ksni::OfflineReason) -> bool {
        false // GIO watches for the next panel.
    }

    fn menu_about_to_show(&mut self) {
        // ksni can ask for menu() at any time. Only AboutToShow starts a
        // health check. There is no dismissal callback, so never poll.
        self.checks.clear();
        for (machine, state) in &self.menu.machines {
            if state.is_some() {
                continue;
            }
            let machine = machine.clone();
            let id = machine.id;
            let answers = self.answers.clone();
            let task = tokio::spawn(async move {
                let status = match probe::problem(&machine).await {
                    None => Status("Available", image::Dot::Green),
                    Some(problem) => Status::of(&problem),
                };
                let _ = answers.send((id, tokio::task::id(), status));
            });
            self.checks.insert(
                id,
                Check {
                    task,
                    status: Status::of(&ConnectionState::Disconnected),
                },
            );
        }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items = Vec::new();
        for (machine, state) in &self.menu.machines {
            let status = state
                .or_else(|| self.checks.get(&machine.id).map(|c| c.status))
                .unwrap_or_else(|| Status::of(&ConnectionState::Disconnected));
            let mut item = Self::item(
                &format!("{} — {}", machine.name, status.0),
                Action::Machine(machine.id),
            );
            item.icon_data = status.1.png();
            items.push(item.into());
        }
        if !items.is_empty() {
            items.push(MenuItem::Separator);
        }
        if self.menu.microphone {
            items.push(Self::item("Turn Off Microphone", Action::StopMicrophone).into());
        }
        if self.menu.camera {
            items.push(Self::item("Turn Off Camera", Action::StopCamera).into());
        }
        items.push(Self::item("Add Machine…", Action::Add).into());
        let mut overview = Self::item("Show All Machines", Action::Overview);
        overview.enabled = self.menu.overview;
        items.push(overview.into());
        items.push(Self::item("Open voxl", Action::Show).into());
        items.push(Self::item("Quit voxl", Action::Quit).into());
        items
    }
}
