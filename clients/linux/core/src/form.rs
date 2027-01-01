//! Add or edit a machine, as in VoxlKit/MachineForm.swift.
//!
//! Keep `MachineForm::new(existing)` on the main thread. For edits, read the password
//! off-thread and fill the field with `form.load_password(result)`. Split pasted links
//! with `ServerAddress::parse` first. Call `edited()` on field changes.
//!
//! Spawn the future, if any, from this call on the runtime.
//! ```text
//! form.submit(&address, &name, &password, async |a| {
//!     probe::find(a).await.map(|f| (f.url, f.certificate))
//! })
//! ```
//! Pass its output to `form.finish(result)` on the main thread. Show `busy()`,
//! `problem()` and `question()`. Offer `confirm()` and `back()` for questions.
//! Both `finish()` and `confirm()` can return `Some((machine, password))`. Disable
//! editing during `model.save`, call `form.saved(result)` and close on `Some(id)`.
//! Call `cancel()` on dismissal. Both `cancel()` and `edited()` stop the probe.

use crate::address::ServerAddress;
use crate::library::Machine;
use crate::secrets::SecretError;
use std::mem;
use tokio::sync::oneshot;
use url::{Position, Url};
use uuid::Uuid;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CertificateChange {
    /// Host and port.
    pub host: String,
    pub trusted: Option<String>,
    pub presented: String,
}

impl CertificateChange {
    pub fn new(url: &Url, trusted: Option<String>, presented: String) -> Self {
        Self {
            host: url[Position::BeforeHost..Position::AfterPort].to_owned(),
            trusted,
            presented,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Question {
    Certificate(CertificateChange),
    Unencrypted { host: String },
}

/// None for the password means leave the saved one alone.
pub type Save = (Machine, Option<String>);

enum Phase {
    Idle,
    Probing {
        id: Uuid,
        // Dropping the sender wakes the probe even when the network is silent.
        _cancel: oneshot::Sender<()>,
        name: String,
        password: Option<String>,
    },
    Asking(Question, Save),
    Saving(Uuid),
    Closed,
}

/// A reply may already be on its way when the user changes a field.
pub struct ProbeResult {
    id: Uuid,
    address: ServerAddress,
    found: Option<(Url, Option<String>)>,
}

pub struct MachineForm {
    existing: Option<Machine>,
    saved_password: String,
    reuse_at: Option<Url>,
    problem: Option<String>,
    phase: Phase,
}

impl MachineForm {
    pub fn new(existing: Option<Machine>) -> Self {
        Self {
            existing,
            saved_password: String::new(),
            reuse_at: None,
            problem: None,
            phase: Phase::Idle,
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Probing { .. } | Phase::Saving(_))
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    pub fn question(&self) -> Option<&Question> {
        match &self.phase {
            Phase::Asking(question, _) => Some(question),
            _ => None,
        }
    }

    /// The result of reading the existing machine's password off the main thread.
    pub fn load_password(&mut self, result: Result<Option<String>, SecretError>) -> String {
        if self.existing.is_none() || !matches!(self.phase, Phase::Idle) {
            return String::new();
        }
        self.saved_password = match result {
            Ok(password) => password.unwrap_or_default(),
            Err(error) => {
                self.problem = Some(format!(
                    "{error} It stays as it is unless you enter a new one."
                ));
                String::new()
            }
        };
        self.saved_password.clone()
    }

    /// The returned future owns its inputs and doesn't borrow the form.
    pub fn submit<F>(
        &mut self,
        address: &str,
        name: &str,
        password: &str,
        find: F,
    ) -> Option<impl Future<Output = ProbeResult> + use<F>>
    where
        F: AsyncFnOnce(&ServerAddress) -> Option<(Url, Option<String>)>,
    {
        if !matches!(self.phase, Phase::Idle) {
            return None;
        }
        let mut address = ServerAddress::parse(address)?;
        // The password belongs to the form alone, even for a pasted sign-in link.
        address.password = None;
        let id = Uuid::new_v4();
        let (cancel, cancelled) = oneshot::channel();
        self.problem = None;
        self.phase = Phase::Probing {
            id,
            _cancel: cancel,
            name: name.trim().to_owned(),
            password: (self.existing.is_none() || password != self.saved_password)
                .then(|| password.to_owned()),
        };
        Some(async move {
            let found = tokio::select! {
                biased;
                _ = cancelled => None,
                found = find(&address) => found,
            };
            ProbeResult { id, address, found }
        })
    }

    /// Accept only the current reply. An existing machine may just be asleep.
    pub fn finish(&mut self, result: ProbeResult) -> Option<Save> {
        let (name, password) = match &mut self.phase {
            Phase::Probing {
                id, name, password, ..
            } if *id == result.id => (mem::take(name), password.take()),
            _ => return None,
        };
        self.phase = Phase::Idle;
        let existing = self.existing.as_ref();
        let offline = result.found.is_none();
        let (url, presented) = match result.found {
            Some((url, pin))
                if result.address.candidates.contains(&url)
                    && (pin.is_none() || url.scheme() == "https") =>
            {
                (url, pin)
            }
            Some(_) => {
                self.problem = Some("The machine answered at an unexpected address.".into());
                return None;
            }
            None if existing.is_some() => (result.address.candidates.into_iter().next()?, None),
            None => {
                self.problem = Some(format!(
                    "No voxl found at {}. Check that it’s running there and that this computer can reach it.",
                    result.address.host
                ));
                return None;
            }
        };
        // A pre-filled (or unreadable) password isn't consent to give it to a new host.
        if password.is_none()
            && existing.is_some_and(|m| m.url.host() != url.host())
            && self.reuse_at.take().as_ref() != Some(&url)
        {
            self.problem = Some(format!(
                "The host changed. Save again to use the saved password at {}.",
                &url[Position::BeforeHost..Position::AfterPort]
            ));
            self.reuse_at = Some(url);
            return None;
        }
        let known = existing
            .filter(|m| url.scheme() == "https" && url.host() == m.url.host())
            .and_then(|m| m.certificate.clone());
        let question = if let Some(new) = &presented
            && Some(new) != known.as_ref()
        {
            Some(Question::Certificate(CertificateChange::new(
                &url,
                known.clone(),
                new.clone(),
            )))
        } else if crate::probe::is_unprotected(&url) {
            Some(Question::Unencrypted {
                host: url.host_str()?.to_owned(),
            })
        } else {
            None
        };
        let machine = Machine {
            id: existing.map_or_else(Uuid::new_v4, |m| m.id),
            name: if name.is_empty() {
                ServerAddress::parse(url.as_str())
                    .map_or_else(|| "Machine".into(), |a| a.suggested_name().to_owned())
            } else {
                name
            },
            url,
            certificate: if offline { known } else { presented },
            os: existing.and_then(|m| m.os.clone()),
        };
        if let Some(question) = question {
            self.phase = Phase::Asking(question, (machine, password));
            None
        } else {
            self.phase = Phase::Saving(machine.id);
            Some((machine, password))
        }
    }

    pub fn confirm(&mut self) -> Option<Save> {
        match mem::replace(&mut self.phase, Phase::Idle) {
            Phase::Asking(_, save) => {
                self.phase = Phase::Saving(save.0.id);
                Some(save)
            }
            phase => {
                self.phase = phase;
                None
            }
        }
    }

    /// Give the dialog the saved machine's id exactly once. A failed save can be retried.
    pub fn saved(&mut self, result: Result<(), SecretError>) -> Option<Uuid> {
        let Phase::Saving(id) = self.phase else {
            return None;
        };
        match result {
            Ok(()) => {
                self.phase = Phase::Closed;
                Some(id)
            }
            Err(error) => {
                self.phase = Phase::Idle;
                self.problem = Some(format!("{error} Nothing was changed."));
                None
            }
        }
    }

    pub fn back(&mut self) {
        if matches!(self.phase, Phase::Asking(..)) {
            self.phase = Phase::Idle;
        }
    }

    pub fn edited(&mut self) {
        self.reuse_at = None;
        if matches!(self.phase, Phase::Probing { .. } | Phase::Asking(..)) {
            self.phase = Phase::Idle;
        }
    }

    /// True only on the first dismissal. A save already handed off can't be undone.
    pub fn cancel(&mut self) -> bool {
        !matches!(mem::replace(&mut self.phase, Phase::Closed), Phase::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn machine() -> Machine {
        Machine {
            id: Uuid::new_v4(),
            name: "pi".into(),
            url: Url::parse("https://10.0.0.2:6901").unwrap(),
            certificate: Some("OLD".into()),
            os: Some("linux".into()),
        }
    }

    async fn offline(_: &ServerAddress) -> Option<(Url, Option<String>)> {
        None
    }

    async fn online(address: &ServerAddress) -> Option<(Url, Option<String>)> {
        assert!(address.password.is_none());
        Some((address.candidates[0].clone(), None))
    }

    #[tokio::test]
    async fn unencrypted_even_when_offline() {
        let existing = machine();
        let mut f = MachineForm::new(Some(existing.clone()));
        let http = "http://10.0.0.9:6901";
        let reply = f.submit(http, "pi", "secret", offline).unwrap().await;
        assert!(f.finish(reply).is_none());
        assert_eq!(
            f.question(),
            Some(&Question::Unencrypted {
                host: "10.0.0.9".into()
            })
        );
        f.back();
        assert!(f.confirm().is_none());

        let reply = f.submit(http, "pi", "secret", offline).unwrap().await;
        assert!(f.finish(reply).is_none());
        let (saved, _) = f.confirm().unwrap();
        assert_eq!(saved.url.as_str(), "http://10.0.0.9:6901/");
        assert!(saved.certificate.is_none());
        assert!(f.confirm().is_none());
        assert_eq!(f.saved(Ok(())), Some(existing.id));
        assert_eq!(f.saved(Ok(())), None);
        assert!(!f.cancel());
    }

    #[tokio::test]
    async fn sleeping_https_machine_keeps_its_pin_on_a_new_port() {
        let mut f = MachineForm::new(Some(machine()));
        let reply = f
            .submit("https://10.0.0.2:7000", " pi ", "secret", offline)
            .unwrap()
            .await;
        let (saved, _) = f.finish(reply).unwrap();
        assert!(f.question().is_none());
        assert_eq!(saved.certificate.as_deref(), Some("OLD"));
        assert_eq!(saved.os.as_deref(), Some("linux"));
        assert_eq!(saved.name, "pi");
    }

    #[tokio::test]
    async fn cancel_closes_once_and_ignores_a_queued_reply() {
        let mut f = MachineForm::new(None);
        let reply = f.submit("pi", "", "secret", online).unwrap().await;
        assert!(f.cancel());
        assert!(f.finish(reply).is_none());
        assert!(!f.cancel());
        assert!(f.submit("pi", "", "secret", online).is_none());
        assert!(!f.busy());
    }

    #[tokio::test]
    async fn edit_ignores_old_reply_while_next_probe_runs() {
        let mut f = MachineForm::new(None);
        let first = f.submit("10.0.0.2", "first", "one", online).unwrap().await;
        assert!(f.busy());
        assert!(f.submit("10.0.0.3", "second", "two", online).is_none());
        f.edited();
        assert!(!f.busy());
        let second = f.submit("10.0.0.3", "second", "two", online).unwrap();
        assert!(f.finish(first).is_none());
        assert!(f.busy());
        let (saved, password) = f.finish(second.await).unwrap();
        assert_eq!(saved.name, "second");
        assert!(password.as_deref() == Some("two"));
    }

    #[tokio::test]
    async fn cancelling_or_editing_drops_an_in_flight_probe() {
        for cancel in [false, true] {
            let mut f = MachineForm::new(None);
            let (started, ready) = oneshot::channel();
            let (answer, waiting) = oneshot::channel();
            let probe = f
                .submit("pi", "", "", async move |_| {
                    let _ = started.send(());
                    waiting.await.ok()
                })
                .unwrap();
            let task = tokio::spawn(probe);
            ready.await.unwrap();
            if cancel {
                f.cancel();
            } else {
                f.edited();
            }
            let reply = tokio::time::timeout(Duration::from_secs(2), task)
                .await
                .unwrap()
                .unwrap();
            assert!(answer.is_closed());
            assert!(f.finish(reply).is_none());
            assert!(!f.busy());
            assert!(f.problem().is_none());
        }
    }

    #[tokio::test]
    async fn changed_certificate_is_shown_next_to_the_trusted_one() {
        let mut f = MachineForm::new(Some(machine()));
        let reply = f
            .submit("10.0.0.2:6901", "pi", "secret", async |a| {
                Some((a.candidates[0].clone(), Some("NEW".into())))
            })
            .unwrap()
            .await;
        assert!(f.finish(reply).is_none());
        assert_eq!(
            f.question(),
            Some(&Question::Certificate(CertificateChange {
                host: "10.0.0.2:6901".into(),
                trusted: Some("OLD".into()),
                presented: "NEW".into(),
            }))
        );
        assert_eq!(f.confirm().unwrap().0.certificate.as_deref(), Some("NEW"));
    }

    #[tokio::test]
    async fn unreadable_password_is_not_replaced() {
        let mut f = MachineForm::new(Some(machine()));
        assert!(
            f.load_password(Err(SecretError("Locked.".into())))
                .is_empty()
        );
        assert!(f.problem().is_some());
        let reply = f.submit("10.0.0.2", "renamed", "", offline).unwrap().await;
        assert!(f.finish(reply).unwrap().1.is_none());
    }

    #[tokio::test]
    async fn refused_save_leaves_the_form_open() {
        let mut f = MachineForm::new(None);
        let reply = f.submit("pi.local", "", "secret", online).unwrap().await;
        let (saved, _) = f.finish(reply).unwrap();
        assert_eq!(saved.name, "pi");
        assert!(f.busy());
        assert_eq!(f.saved(Err(SecretError("Locked.".into()))), None);
        assert!(!f.busy());
        assert_eq!(f.problem(), Some("Locked. Nothing was changed."));
        assert!(f.submit("pi.local", "", "secret", online).is_some());
    }

    #[tokio::test]
    async fn new_machine_must_answer_and_can_be_retried() {
        let mut f = MachineForm::new(None);
        assert!(f.submit("bad address", "", "", offline).is_none());
        let reply = f.submit("pi.local", "", "", offline).unwrap().await;
        assert!(f.finish(reply).is_none());
        assert!(!f.busy());
        assert_eq!(
            f.problem(),
            Some(
                "No voxl found at pi.local. Check that it’s running there and that this computer can reach it."
            )
        );
        let reply = f
            .submit("https://pi.local/?token=x", "", "x", online)
            .unwrap()
            .await;
        assert!(f.problem().is_none());
        let (saved, password) = f.finish(reply).unwrap();
        assert_eq!(saved.url.as_str(), "https://pi.local/");
        assert!(password.as_deref() == Some("x"));
    }

    #[tokio::test]
    async fn only_local_http_skips_confirmation() {
        for host in ["localhost", "127.0.0.1", "[::1]", "pi.local"] {
            let mut f = MachineForm::new(None);
            let reply = f
                .submit(&format!("http://{host}"), "", "", online)
                .unwrap()
                .await;
            let save = f.finish(reply);
            if host == "pi.local" {
                assert!(save.is_none());
                assert!(matches!(f.question(), Some(Question::Unencrypted { .. })));
                f.edited();
                assert!(f.confirm().is_none());
            } else {
                assert!(save.is_some());
            }
        }
    }

    #[tokio::test]
    async fn a_pin_belongs_only_to_its_host_and_only_while_needed() {
        let mut f = MachineForm::new(Some(machine()));
        let reply = f
            .submit("10.0.0.3", "", "new", async |a| {
                Some((a.candidates[0].clone(), Some("OLD".into())))
            })
            .unwrap()
            .await;
        assert!(f.finish(reply).is_none());
        assert!(matches!(
            f.question(),
            Some(Question::Certificate(CertificateChange {
                trusted: None,
                ..
            }))
        ));
        f.back();
        let reply = f.submit("10.0.0.2", "", "", online).unwrap().await;
        assert!(f.finish(reply).unwrap().0.certificate.is_none());
    }

    #[tokio::test]
    async fn unchanged_password_is_preserved_and_clearing_it_is_explicit() {
        for input in ["saved", ""] {
            let mut f = MachineForm::new(Some(machine()));
            f.load_password(Ok(Some("saved".into())));
            let reply = f.submit("10.0.0.2", "", input, online).unwrap().await;
            let (_, password) = f.finish(reply).unwrap();
            assert!(password.as_deref() == input.is_empty().then_some(""));
        }
    }

    #[tokio::test]
    async fn discovery_cannot_redirect_a_save() {
        let mut f = MachineForm::new(None);
        let reply = f
            .submit("https://pi", "", "synthetic", async |_| {
                Some((Url::parse("https://other").unwrap(), None))
            })
            .unwrap()
            .await;
        assert!(f.finish(reply).is_none());
        assert!(f.problem().is_some());
    }

    #[tokio::test]
    async fn moving_a_saved_password_requires_explicit_consent() {
        let mut f = MachineForm::new(Some(machine()));
        f.load_password(Ok(Some("saved".into())));
        for host in ["other", "third"] {
            let reply = f.submit(host, "", "saved", online).unwrap().await;
            assert!(f.finish(reply).is_none());
            assert!(f.problem().is_some_and(|s| s.contains(host)));
            f.edited();
        }
        let reply = f.submit("third", "", "saved", online).unwrap().await;
        assert!(f.finish(reply).is_none());
        let reply = f.submit("third", "", "saved", online).unwrap().await;
        assert!(f.finish(reply).unwrap().1.is_none());
    }
}
