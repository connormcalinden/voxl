//! One machine's uploads and downloads. Mirrors Files/Transfers.swift.

mod upload;

use crate::notify::Notifier;
use gtk::glib;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinSet};
use uuid::Uuid;
pub use voxl_client_core::files::{Conflict, Destination, RemoteFile, RemoteFolder};
use voxl_client_core::files::{FileClient, RemotePath, TransferMeter, TransferProblem};
use voxl_client_core::library::Machine;
use voxl_client_core::names::LocalName;
use voxl_client_core::protocol::Hello;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransfersChange {
    Progress,
    /// An upload ended, including a partial success. Refresh the listing.
    Done,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

#[derive(Clone, Debug)]
pub enum Phase {
    Waiting,
    Running(TransferMeter),
    Done(String, Option<PathBuf>),
    Staged(PathBuf),
    Failed(String),
}

impl Phase {
    pub fn active(&self) -> bool {
        matches!(self, Self::Waiting | Self::Running(_))
    }
}

#[derive(Clone)]
pub struct Notice {
    pub id: Uuid,
    pub direction: Direction,
    pub title: String,
    pub phase: Phase,
}

struct Job {
    notice: Notice,
    begin: Option<oneshot::Sender<()>>,
    task: AbortHandle,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Connection {
    rt: Handle,
    client: FileClient,
    os: Option<String>,
    place: String,
    // Dropping this also cancels any folder listings.
    closed: tokio::sync::watch::Sender<()>,
}

#[derive(Default)]
pub struct Transfers {
    pub changed: Notifier<TransfersChange>,
    connection: RefCell<Option<Connection>>,
    suspended: RefCell<Option<Connection>>,
    jobs: RefCell<Vec<Job>>,
    hint: RefCell<Option<String>>,
}

impl Transfers {
    pub fn new() -> Rc<Self> {
        Rc::default()
    }

    pub fn hint(&self) -> Option<String> {
        self.hint.borrow().clone()
    }

    pub fn set_hint(&self, hint: Option<String>) {
        if *self.hint.borrow() != hint {
            self.hint.replace(hint);
            self.changed.emit(&TransfersChange::Progress);
        }
    }

    pub fn connect(&self, rt: &Handle, machine: Machine, password: String) {
        self.stop(None);
        *self.connection.borrow_mut() = Some(Connection {
            rt: rt.clone(),
            client: FileClient::new(machine, password),
            os: None,
            place: RemotePath::title(""),
            closed: tokio::sync::watch::channel(()).0,
        });
    }

    /// File pickers, conflict dialogs and drags can outlive the connection they began on.
    pub fn still_connected(&self) -> Option<impl Fn() -> bool + Clone + use<>> {
        let closed = self.connection.borrow().as_ref()?.closed.subscribe();
        Some(move || !closed.is_closed())
    }

    pub fn connected(&self, hello: &Hello) {
        // Try Again can succeed on the same session after the server refused it.
        if let Some(c) = self.suspended.take() {
            self.connection.replace(Some(c));
        }
        if let Some(c) = self.connection.borrow_mut().as_mut() {
            c.os.clone_from(&hello.os);
            c.place = RemotePath::title(hello.files.as_ref().map_or("", |a| &a.folder));
        }
    }

    /// Ends everything, deleting what's half done. Never wake the next waiting job.
    pub fn stop(&self, why: Option<&str>) {
        let connection = self.connection.take();
        if why.is_none() {
            self.suspended.take();
        } else if let Some(mut c) = connection {
            // Invalidate every outstanding request before a possible retry. Only a
            // fresh hello from this session can enable new requests.
            c.closed = tokio::sync::watch::channel(()).0;
            self.suspended.replace(Some(c));
        }
        let mut changed = self.hint.take().is_some();
        self.jobs.borrow_mut().retain_mut(|job| {
            if !job.notice.phase.active() {
                return true;
            }
            changed = true;
            job.task.abort();
            if let Some(reason) = why {
                job.notice.phase = Phase::Failed(reason.to_owned());
                true
            } else {
                false
            }
        });
        if changed {
            self.changed.emit(&TransfersChange::Progress);
        }
    }

    /// Cancels an active transfer or dismisses a message.
    pub fn cancel(&self, id: Uuid) {
        let mut jobs = self.jobs.borrow_mut();
        let Some(i) = jobs.iter().position(|j| j.notice.id == id) else {
            return;
        };
        let job = jobs.remove(i);
        let upload = job.notice.direction == Direction::Upload && job.notice.phase.active();
        drop(job);
        drop(jobs);
        self.changed.emit(if upload {
            &TransfersChange::Done
        } else {
            &TransfersChange::Progress
        });
    }

    /// Running, otherwise waiting, otherwise the last message.
    pub fn current(&self, direction: Option<Direction>) -> Option<Notice> {
        let jobs = self.jobs.borrow();
        let mut shown = jobs
            .iter()
            .map(|j| &j.notice)
            .filter(|n| direction.is_none_or(|d| n.direction == d));
        let mut notice = shown
            .clone()
            .find(|n| matches!(n.phase, Phase::Running(_)))
            .or_else(|| shown.clone().find(|n| n.phase.active()))
            .or_else(|| shown.next_back())?
            .clone();
        let more = jobs
            .iter()
            .filter(|j| {
                j.notice.direction == notice.direction
                    && j.notice.id != notice.id
                    && j.notice.phase.active()
            })
            .count();
        if more != 0 {
            notice.title.push_str(&format!(" and {more} more"));
        }
        Some(notice)
    }

    // Only the first active job in either direction gets the go-ahead. The order
    // comes from the main thread, regardless of when Tokio polls the tasks.
    fn advance(&self, direction: Direction) {
        if let Some(job) = self
            .jobs
            .borrow_mut()
            .iter_mut()
            .find(|j| j.notice.direction == direction && j.notice.phase.active())
            && let Some(begin) = job.begin.take()
        {
            let _ = begin.send(());
        }
    }

    fn start<F: Future<Output = Phase> + Send + 'static>(
        self: &Rc<Self>,
        rt: &Handle,
        direction: Direction,
        title: String,
        work: impl FnOnce(oneshot::Sender<TransferMeter>) -> F + Send + 'static,
    ) -> glib::JoinHandle<Phase> {
        let id = Uuid::new_v4();
        let (begin, ready) = oneshot::channel();
        let (running, meter) = oneshot::channel();
        let task = rt.spawn(async move {
            if ready.await.is_err() {
                return Phase::Failed("Cancelled.".into());
            }
            work(running).await
        });
        let mut jobs = self.jobs.borrow_mut();
        jobs.retain(|j| j.notice.direction != direction || j.notice.phase.active());
        jobs.push(Job {
            notice: Notice {
                id,
                direction,
                title,
                phase: Phase::Waiting,
            },
            begin: Some(begin),
            task: task.abort_handle(),
        });
        drop(jobs);
        self.advance(direction);
        self.changed.emit(&TransfersChange::Progress);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            if let Ok(meter) = meter.await
                && let Some(t) = weak.upgrade()
            {
                t.update(id, Phase::Running(meter));
            }
            let result = match task.await {
                Ok(phase) => phase,
                Err(e) if e.is_cancelled() => Phase::Failed("Cancelled.".into()),
                Err(_) => Phase::Failed(TransferProblem::LostConnection.to_string()),
            };
            if let Some(t) = weak.upgrade() {
                t.update(id, result.clone());
                t.advance(direction);
            }
            result
        })
    }

    fn update(self: &Rc<Self>, id: Uuid, phase: Phase) {
        let mut jobs = self.jobs.borrow_mut();
        let Some(job) = jobs
            .iter_mut()
            .find(|j| j.notice.id == id && j.notice.phase.active())
        else {
            return;
        };
        let uploaded = job.notice.direction == Direction::Upload && !phase.active();
        let done = matches!(phase, Phase::Done(..) | Phase::Staged(_));
        job.notice.phase = phase;
        drop(jobs);
        self.changed.emit(if uploaded {
            &TransfersChange::Done
        } else {
            &TransfersChange::Progress
        });
        if done {
            let weak = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                glib::timeout_future(Duration::from_secs(6)).await;
                if let Some(t) = weak.upgrade() {
                    t.cancel(id);
                }
            });
        }
    }

    pub fn upload(self: &Rc<Self>, paths: Vec<PathBuf>, at: Option<(i32, i32)>) {
        if let Some(upload) = self.prepare_drop(at) {
            upload(paths);
        }
    }

    /// Note the app under the pointer at release, before the source gives us the files.
    /// A late response from the source must never upload to a replacement connection.
    pub fn prepare_drop(
        self: &Rc<Self>,
        at: Option<(i32, i32)>,
    ) -> Option<impl FnOnce(Vec<PathBuf>) -> bool + use<>> {
        let connection = self.connection.borrow();
        let c = connection.as_ref()?;
        let closed = c.closed.subscribe();
        let mut batch = JoinSet::new();
        if let Some((x, y)) = at {
            let client = c.client.clone();
            let mut stop = closed.clone();
            batch.spawn_on(
                async move {
                    tokio::select! {
                        id = client.start_drop(x, y) => id,
                        // Bound the whole reservation, including DNS and TLS.
                        _ = tokio::time::sleep(Duration::from_secs(3)) => None,
                        _ = stop.changed() => None,
                    }
                },
                &c.rt,
            );
        }
        let weak = Rc::downgrade(self);
        Some(move |paths: Vec<PathBuf>| {
            let Some(t) = weak.upgrade() else {
                return false;
            };
            if closed.is_closed() {
                return false;
            }
            let title = match paths.as_slice() {
                [] => return false,
                [path] => format!("Sending “{}”", display_name(path)),
                _ => format!("Sending {} items", paths.len()),
            };
            let connection = t.connection.borrow();
            let Some(c) = connection.as_ref() else {
                return false;
            };
            let (rt, client, os, place) = (
                c.rt.clone(),
                c.client.clone(),
                c.os.clone(),
                c.place.clone(),
            );
            drop(connection);
            t.start(&rt, Direction::Upload, title, move |running| {
                upload::send(client, paths, os, place, batch, running)
            });
            true
        })
    }

    pub async fn list(&self, folder: &str) -> Result<RemoteFolder, String> {
        let mut tasks = JoinSet::new();
        {
            let connection = self.connection.borrow();
            let c = connection
                .as_ref()
                .ok_or_else(|| TransferProblem::LostConnection.to_string())?;
            let client = c.client.clone();
            let folder = folder.to_owned();
            let mut closed = c.closed.subscribe();
            tasks.spawn_on(
                async move {
                    tokio::select! {
                        result = client.list(&folder) => result,
                        _ = closed.changed() => Err(TransferProblem::LostConnection),
                    }
                },
                &c.rt,
            );
        }
        tasks
            .join_next()
            .await
            .and_then(Result::ok)
            .unwrap_or(Err(TransferProblem::LostConnection))
            .map_err(|e| e.to_string())
    }

    /// Returns the actual saved path. See ui::notices::downloads for progress and cancel.
    pub async fn download(
        self: &Rc<Self>,
        file: RemoteFile,
        folder: String,
        destination: Destination,
    ) -> Result<PathBuf, String> {
        self.fetch(file, folder, destination, false).await
    }

    pub async fn stage(
        self: &Rc<Self>,
        file: RemoteFile,
        folder: String,
        destination: Destination,
    ) -> Result<PathBuf, String> {
        self.fetch(file, folder, destination, true).await
    }

    async fn fetch(
        self: &Rc<Self>,
        file: RemoteFile,
        folder: String,
        destination: Destination,
        for_drag: bool,
    ) -> Result<PathBuf, String> {
        let (rt, client) = self
            .connection
            .borrow()
            .as_ref()
            .map(|c| (c.rt.clone(), c.client.clone()))
            .ok_or_else(|| TransferProblem::LostConnection.to_string())?;
        let name = LocalName::clean(&destination.name);
        let result = self
            .start(
                &rt,
                Direction::Download,
                format!("Saving “{name}”"),
                move |running| async move {
                    let meter = TransferMeter::new((!file.is_folder).then_some(file.size));
                    let _ = running.send(meter.clone());
                    match client.download(&file, &folder, destination, &meter).await {
                        Ok(path) if for_drag => Phase::Staged(path),
                        Ok(path) => {
                            let place = path.parent().map(display_name).unwrap_or_default();
                            Phase::Done(
                                format!("Saved “{}” in “{place}”.", display_name(&path)),
                                Some(path),
                            )
                        }
                        Err(e) => Phase::Failed(format!("“{name}” wasn’t saved. {e}")),
                    }
                },
            )
            .await;
        match result {
            Ok(Phase::Done(_, Some(path)) | Phase::Staged(path)) => Ok(path),
            Ok(Phase::Failed(message)) => Err(message),
            _ => Err(TransferProblem::LostConnection.to_string()),
        }
    }
}

fn display_name(path: &Path) -> String {
    LocalName::clean(&path.file_name().unwrap_or_default().to_string_lossy())
}

#[cfg(test)]
mod tests;
