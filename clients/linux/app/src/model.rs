//! The saved machines, the open tabs and a session for each. Mirrors AppModel.swift.

use crate::mic::Microphone;
use crate::notify::Notifier;
use crate::session::{Session, SessionChange};
use gtk::{gio, glib};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use uuid::Uuid;
use voxl_client_core::library::{Library, Machine, MachineStore};
use voxl_client_core::secrets::{SecretError, SecretStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelChange {
    /// Machines, tabs, their order, windows of their own, or the selection.
    Library,
    /// A session's `SessionChange::Status`.
    Session(Uuid),
    /// The overview opened or closed: meanwhile no machine in any window gets input.
    Overview,
    /// The Files panel opened or closed.
    Files,
}

pub struct AppModel {
    pub changed: Notifier<ModelChange>,
    pub microphone: Rc<Microphone>,
    pub secrets: Arc<dyn SecretStore>,
    runtime: tokio::runtime::Runtime,
    store: MachineStore,
    library: RefCell<Library>,
    sessions: RefCell<HashMap<Uuid, Rc<Session>>>,
    showing_all: Cell<bool>,
    showing_files: Cell<bool>,
}

async fn wallet<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, SecretError> + Send + 'static,
) -> Result<T, SecretError> {
    gio::spawn_blocking(operation)
        .await
        .unwrap_or_else(|_| Err(SecretError("The desktop wallet stopped responding.".into())))
}

impl AppModel {
    pub fn new(store: MachineStore, secrets: Arc<dyn SecretStore>) -> Rc<Self> {
        let mut library = store.load();
        let mut known: std::collections::HashSet<_> =
            library.machines.iter().map(|m| m.id).collect();
        library.tabs.retain(|t| known.remove(t));
        if library.selected.is_some_and(|s| !library.tabs.contains(&s)) {
            library.selected = library.tabs.first().copied();
        }
        Rc::new(Self {
            changed: Notifier::default(),
            microphone: Microphone::new(),
            secrets,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("tokio runtime"),
            store,
            library: RefCell::new(library),
            sessions: RefCell::default(),
            showing_all: Cell::default(),
            showing_files: Cell::default(),
        })
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        self.runtime.handle()
    }
    pub fn machines(&self) -> Vec<Machine> {
        self.library.borrow().machines.clone()
    }
    pub fn machine(&self, id: Uuid) -> Option<Machine> {
        self.library.borrow().machine(id).cloned()
    }
    pub fn session(&self, id: Uuid) -> Option<Rc<Session>> {
        self.sessions.borrow().get(&id).cloned()
    }
    fn sessions_of(&self, ids: &[Uuid]) -> Vec<Rc<Session>> {
        ids.iter().filter_map(|id| self.session(*id)).collect()
    }
    /// All open machines in tab order, including those in their own windows.
    pub fn tab_order(&self) -> Vec<Uuid> {
        self.library.borrow().tabs.clone()
    }
    /// The main window's tabs.
    pub fn tabs(&self) -> Vec<Rc<Session>> {
        let ids = self.library.borrow().shown();
        self.sessions_of(&ids)
    }
    /// The machines with a window of their own.
    pub fn expanded(&self) -> Vec<Rc<Session>> {
        let ids = self.library.borrow().expanded().to_vec();
        self.sessions_of(&ids)
    }
    pub fn selected(&self) -> Option<Rc<Session>> {
        let id = self.library.borrow().selected?;
        self.session(id)
    }

    pub fn is_showing_all(&self) -> bool {
        self.showing_all.get()
    }
    pub fn set_showing_all(&self, on: bool) {
        if self.showing_all.replace(on) != on {
            for s in self.sessions.borrow().values() {
                s.input.set_enabled(!on);
            }
            self.changed.emit(&ModelChange::Overview);
        }
    }
    pub fn is_showing_files(&self) -> bool {
        self.showing_files.get()
    }
    pub fn set_showing_files(&self, on: bool) {
        if self.showing_files.replace(on) != on {
            self.changed.emit(&ModelChange::Files);
        }
    }

    /// Reopens the tabs of the last launch.
    pub fn restore(self: &Rc<Self>) {
        let (machines, first) = {
            let l = self.library.borrow();
            (
                l.tabs
                    .iter()
                    .filter_map(|id| l.machine(*id).cloned())
                    .collect::<Vec<_>>(),
                l.tabs.first().copied(),
            )
        };
        for m in machines {
            self.start_session(m);
        }
        if self.selected().is_none() {
            self.library.borrow_mut().selected = first;
        }
        self.changed.emit(&ModelChange::Library);
    }

    /// Shows a machine, in a new tab if it isn't open.
    pub fn select(self: &Rc<Self>, id: Uuid) {
        let Some(machine) = self.machine(id) else {
            return;
        };
        let open = self.session(id).is_some();
        {
            let l = self.library.borrow();
            if l.expanded().contains(&id) || (open && l.selected == Some(id)) {
                return;
            }
        }
        if !open {
            self.start_session(machine);
            self.library.borrow_mut().tabs.push(id);
        }
        self.library.borrow_mut().selected = Some(id);
        self.write();
    }

    /// The tab this many places further on, going around at the ends.
    pub fn select_offset(self: &Rc<Self>, offset: isize) {
        let (tabs, selected) = {
            let l = self.library.borrow();
            (l.shown(), l.selected)
        };
        if let Some(i) = tabs.iter().position(|t| Some(*t) == selected) {
            self.select(tabs[(i as isize + offset).rem_euclid(tabs.len() as isize) as usize]);
        }
    }

    /// Closes the tab and disconnects. The machine stays in the switcher.
    pub fn close(&self, id: Uuid) {
        if !self.library.borrow().tabs.contains(&id) {
            return;
        }
        self.library.borrow_mut().close(id);
        let session = self.sessions.borrow_mut().remove(&id);
        if let Some(s) = session {
            s.stop();
        }
        self.write();
    }

    pub fn move_tab(&self, id: Uuid, to: usize) {
        self.library.borrow_mut().move_tab(id, to);
        self.write();
    }
    /// Moves a machine to a window of its own, or back. Its session goes on as it is.
    pub fn expand(&self, id: Uuid) {
        self.library.borrow_mut().expand(id);
        self.write();
    }
    pub fn put_back(&self, id: Uuid) {
        self.library.borrow_mut().put_back(id);
        self.write();
    }

    /// Saves a new or changed machine, reconnecting if it's open. `None` keeps the saved
    /// password. `done` gets the secret store's problem, in which case nothing changed.
    pub fn save(
        self: &Rc<Self>,
        machine: Machine,
        password: Option<String>,
        done: impl FnOnce(Result<(), SecretError>) + 'static,
    ) {
        let model = self.clone();
        glib::spawn_future_local(async move {
            if let Some(p) = password.clone() {
                let (secrets, id) = (model.secrets.clone(), machine.id);
                if let Err(e) = wallet(move || secrets.set_password(&p, id)).await {
                    return done(Err(e));
                }
            }
            let _ = model
                .library
                .borrow_mut()
                .save(machine.clone(), None, &*model.secrets);
            model.reconnect(machine, password);
            model.write();
            done(Ok(()));
        });
    }

    /// Deletes a machine and its password.
    pub fn remove(self: &Rc<Self>, id: Uuid, done: impl FnOnce(Result<(), SecretError>) + 'static) {
        let model = self.clone();
        glib::spawn_future_local(async move {
            let secrets = model.secrets.clone();
            if let Err(e) = wallet(move || secrets.set_password("", id)).await {
                return done(Err(e));
            }
            model.close(id);
            model.library.borrow_mut().machines.retain(|m| m.id != id);
            crate::settings::forget(id);
            model.write();
            done(Ok(()));
        });
    }

    /// The user accepted the certificate the machine shows now.
    pub fn trust(self: &Rc<Self>, fingerprint: &str, id: Uuid) {
        let machine = self.library.borrow_mut().trust(fingerprint, id);
        if let Some(m) = machine {
            self.reconnect(m, None);
            self.write();
        }
    }

    fn reconnect(self: &Rc<Self>, machine: Machine, password: Option<String>) {
        let Some(s) = self.session(machine.id) else {
            return;
        };
        match password.or_else(|| s.password()) {
            Some(p) => s.connect(self.runtime(), machine, p),
            None => self.load_password(&s),
        }
    }

    fn start_session(self: &Rc<Self>, machine: Machine) {
        let (id, session) = (machine.id, Session::new(machine));
        session.input.set_enabled(!self.is_showing_all());
        let (model, weak) = (Rc::downgrade(self), Rc::downgrade(&session));
        session.changed.connect(move |change| {
            let (Some(model), Some(session)) = (model.upgrade(), weak.upgrade()) else {
                return;
            };
            match change {
                SessionChange::Status => model.changed.emit(&ModelChange::Session(id)),
                SessionChange::MicrophoneLost(loss) => model.microphone.lost(&session, *loss),
                SessionChange::NeedsPassword => model.load_password(&session),
                SessionChange::Platform(os) => {
                    let changed = {
                        let mut l = model.library.borrow_mut();
                        match l.machines.iter_mut().find(|m| m.id == id) {
                            Some(m) if m.os.as_ref() != Some(os) => {
                                m.os = Some(os.clone());
                                true
                            }
                            _ => false,
                        }
                    };
                    if changed {
                        model.write();
                    }
                }
            }
        });
        self.sessions.borrow_mut().insert(id, session.clone());
        self.load_password(&session);
    }

    /// Reads the password off the main thread, then connects. Not without one if it can't be read.
    fn load_password(self: &Rc<Self>, session: &Rc<Session>) {
        let id = session.id;
        let Some(machine) = self.machine(id) else {
            return;
        };
        let generation = session.wait_for_password(machine);
        // A locked wallet may stay that way long after the tab or app closes.
        let (model, session) = (Rc::downgrade(self), Rc::downgrade(session));
        let secrets = self.secrets.clone();
        glib::spawn_future_local(async move {
            let password = wallet(move || secrets.password(id)).await;
            let (Some(model), Some(session)) = (model.upgrade(), session.upgrade()) else {
                return;
            };
            if !session.waiting_for_password(generation)
                || !model.session(id).is_some_and(|s| Rc::ptr_eq(&s, &session))
            {
                return;
            }
            let Some(machine) = model.machine(id) else {
                return;
            };
            match password {
                Ok(p) => session.connect(model.runtime(), machine, p.unwrap_or_default()),
                Err(e) => session.password_failed(e.to_string()),
            }
        });
    }

    fn write(&self) {
        if let Err(e) = self.store.save(&self.library.borrow()) {
            log::error!("couldn't save the machine list: {e}");
        }
        self.changed.emit(&ModelChange::Library);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use voxl_client_core::connection::ConnectionState;

    struct Locked(async_channel::Sender<async_channel::Sender<SecretError>>);

    impl SecretStore for Locked {
        fn password(&self, _: Uuid) -> Result<Option<String>, SecretError> {
            let (answer, wait) = async_channel::bounded(1);
            self.0.send_blocking(answer).unwrap();
            Err(wait.recv_blocking().unwrap())
        }
        fn set_password(&self, _: &str, _: Uuid) -> Result<(), SecretError> {
            unreachable!()
        }
    }

    #[test]
    #[ignore = "requires ./test-desktop.sh"]
    fn a_locked_wallet_cannot_keep_a_closed_tab_alive_or_answer_a_newer_read() {
        let root = std::env::var("VOXL_TEST_ROOT").expect("private desktop");
        assert_eq!(std::env::var("HOME").as_deref(), Ok(root.as_str()));
        adw::init().unwrap();
        let (send, reads) = async_channel::unbounded();
        let store = MachineStore::new(crate::settings::directory());
        let mut library = Library::default();
        let id = Uuid::new_v4();
        library.machines.push(Machine {
            id,
            name: "Test".into(),
            url: "http://127.0.0.1:1".parse().unwrap(),
            certificate: None,
            os: None,
        });
        library.tabs = vec![id, Uuid::new_v4(), id];
        store.save(&library).unwrap();
        let model = AppModel::new(store, Arc::new(Locked(send)));
        let context = glib::MainContext::default();
        context
            .block_on(glib::future_with_timeout(Duration::from_secs(5), async {
                model.restore();
                assert_eq!(model.tab_order(), [id]);
                let closed = Rc::downgrade(&model.selected().unwrap());
                let first = reads.recv().await.unwrap();
                model.close(id);
                assert!(closed.upgrade().is_none());
                model.select(id);
                let second = reads.recv().await.unwrap();
                let current = model.selected().unwrap();
                model.load_password(&current);
                let third = reads.recv().await.unwrap();
                third.try_send(SecretError("latest".into())).unwrap();
                while current.state() == ConnectionState::Connecting {
                    glib::timeout_future(Duration::from_millis(5)).await;
                }
                first.try_send(SecretError("closed".into())).unwrap();
                second.try_send(SecretError("superseded".into())).unwrap();
                while !first.is_closed() || !second.is_closed() {
                    glib::timeout_future(Duration::from_millis(5)).await;
                }
                glib::timeout_future(Duration::from_millis(20)).await;
                assert_eq!(
                    current.state(),
                    ConnectionState::PasswordUnavailable("latest".into())
                );
                assert!(!current.is_started());
                current.retry();
                let retry = reads.recv().await.unwrap();
                current.stop();
                retry.try_send(SecretError("after stop".into())).unwrap();
                glib::timeout_future(Duration::from_millis(20)).await;
                assert!(!current.state().needs_user());
            }))
            .unwrap();
    }
}
