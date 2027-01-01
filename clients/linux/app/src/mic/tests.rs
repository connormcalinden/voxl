//! A private main context, stand-in input and recorded commands. No sound device or display.
use super::*;
use MicrophoneChange::{Off, On, Problem};
use async_channel::Sender;

#[derive(Clone, Default)]
struct Machine(Rc<RefCell<Vec<Bytes>>>);

impl Output for Machine {
    fn enable(&self, on: bool) {
        self.0
            .borrow_mut()
            .push(Bytes::from_static(if on { b"mi,1" } else { b"mi,0" }));
    }
    fn packet(&mut self, packet: Bytes, _: Instant) {
        self.0.borrow_mut().push(packet);
    }
}

fn owner(id: Uuid) -> Owner {
    Owner {
        id,
        session: Weak::new(),
    }
}

fn turn_on(
    mic: &Rc<Microphone>,
    id: Uuid,
    machine: &Machine,
) -> Sender<Result<(Bytes, Instant), String>> {
    let (input, tx, _) = capture::channel();
    mic.toggle_for(owner(id), Some(machine.clone()), || input);
    tx
}

fn drain() {
    let context = glib::MainContext::ref_thread_default();
    while context.iteration(false) {}
}

fn check(test: impl FnOnce(&Rc<Microphone>, &RefCell<Vec<MicrophoneChange>>)) {
    glib::MainContext::new()
        .with_thread_default(|| {
            let mic = Rc::new(Microphone::default());
            let changes = Rc::new(RefCell::new(Vec::new()));
            let log = changes.clone();
            mic.changed.connect(move |change| {
                if *change != MicrophoneChange::PendingChanged {
                    log.borrow_mut().push(change.clone());
                }
            });
            test(&mic, &changes);
            drop(mic);
            drain();
        })
        .expect("private main context");
}

#[test]
fn pending_input_can_be_cancelled_without_a_false_on_indicator() {
    check(|mic, changes| {
        let states = Rc::new(RefCell::new(Vec::new()));
        let (seen, weak) = (states.clone(), Rc::downgrade(mic));
        mic.changed.connect(move |_| {
            let mic = weak.upgrade().unwrap();
            seen.borrow_mut().push((mic.user(), mic.sending_to()));
        });
        let id = Uuid::new_v4();
        let pending = turn_on(mic, id, &Machine::default());
        mic.stop();
        assert!(pending.is_closed());
        assert_eq!(&*states.borrow(), &[(Some(id), None), (None, None)]);
        assert!(changes.borrow().is_empty());
    });
}

#[test]
fn only_a_user_action_for_a_supported_machine_starts_capture() {
    check(|mic, changes| {
        let id = Uuid::new_v4();
        assert_eq!(mic.user(), None);
        mic.toggle_for(owner(id), None::<Machine>, || panic!("unsupported"));
        assert_eq!(mic.user(), None);
        let machine = Machine::default();
        let tx = turn_on(mic, id, &machine);
        assert_eq!(mic.user(), Some(id));
        assert!(changes.borrow().is_empty());
        tx.try_send(Ok((Bytes::from_static(b"one"), Instant::now())))
            .unwrap();
        tx.try_send(Ok((Bytes::from_static(b"two"), Instant::now())))
            .unwrap();
        drain();
        mic.toggle_for(owner(id), Some(machine.clone()), || panic!("already on"));
        assert_eq!(mic.user(), None);
        assert!(tx.is_closed());
        assert_eq!(&*changes.borrow(), &[On, Off(None)]);
        assert_eq!(&*machine.0.borrow(), &["mi,1", "one", "two", "mi,0"]);
    });
}

#[test]
fn switching_stops_the_first_and_only_the_owner_can_lose_it() {
    check(|mic, changes| {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let (first, second) = (Machine::default(), Machine::default());
        let old = turn_on(mic, a, &first);
        old.try_send(Ok((Bytes::from_static(b"first"), Instant::now())))
            .unwrap();
        drain();
        mic.toggle_for(owner(b), None::<Machine>, || panic!("unsupported"));
        assert_eq!(mic.user(), Some(a));
        old.try_send(Ok((Bytes::from_static(b"late"), Instant::now())))
            .unwrap();
        let new = turn_on(mic, b, &second);
        assert!(old.is_closed());
        new.try_send(Ok((Bytes::from_static(b"second"), Instant::now())))
            .unwrap();
        drain();
        assert!(!mic.owns(&owner(a)));
        assert!(mic.owns(&owner(b)));
        assert_eq!(&*first.0.borrow(), &["mi,1", "first", "mi,0"]);
        assert_eq!(&*second.0.borrow(), &["mi,1", "second"]);
        assert_eq!(&*changes.borrow(), &[On, Off(None), On]);
    });
}

#[test]
fn a_cancelled_start_cannot_send_to_a_replacement_connection() {
    check(|mic, changes| {
        let id = Uuid::new_v4();
        let (old, new) = (Machine::default(), Machine::default());
        let tx = turn_on(mic, id, &old);
        tx.try_send(Ok((Bytes::from_static(b"late"), Instant::now())))
            .unwrap();
        tx.try_send(Err("stale error".into())).unwrap();
        mic.stop();
        let current = turn_on(mic, id, &new);
        drain();
        assert!(old.0.borrow().is_empty() && new.0.borrow().is_empty());
        assert!(changes.borrow().is_empty());
        current
            .try_send(Ok((Bytes::from_static(b"now"), Instant::now())))
            .unwrap();
        drain();
        assert_eq!(&*new.0.borrow(), &["mi,1", "now"]);
        assert_eq!(&*changes.borrow(), &[On]);
    });
}

#[test]
fn loss_stays_off_until_asked_again() {
    for (loss, reason) in [
        (MicrophoneLoss::Closed, None),
        (MicrophoneLoss::Disconnected, Some("“test” disconnected")),
        (
            MicrophoneLoss::Taken,
            Some("another device took over on “test”"),
        ),
    ] {
        check(|mic, changes| {
            let id = Uuid::new_v4();
            let machine = Machine::default();
            let tx = turn_on(mic, id, &machine);
            tx.try_send(Ok((Bytes::new(), Instant::now()))).unwrap();
            drain();
            mic.lost_by("test", loss);
            drain();
            assert!(tx.is_closed());
            assert_eq!(mic.user(), None);
            assert_eq!(&*changes.borrow(), &[On, Off(reason.map(String::from))]);
            let next = turn_on(mic, id, &machine);
            next.try_send(Ok((Bytes::new(), Instant::now()))).unwrap();
            drain();
            assert_eq!(&*machine.0.borrow(), &["mi,1", "", "mi,0", "mi,1", ""]);
        });
    }
}

#[test]
fn failed_start_and_unplugging_the_last_device() {
    check(|mic, changes| {
        let id = Uuid::new_v4();
        let machine = Machine::default();
        let tx = turn_on(mic, id, &machine);
        tx.try_send(Err("denied".into())).unwrap();
        drain();
        assert_eq!(mic.user(), None);
        assert!(machine.0.borrow().is_empty());
        assert_eq!(&*changes.borrow(), &[Problem("denied".into())]);
        let tx = turn_on(mic, id, &machine);
        tx.try_send(Ok((Bytes::new(), Instant::now()))).unwrap();
        tx.try_send(Err("no input".into())).unwrap();
        drain();
        assert_eq!(mic.user(), None);
        assert!(tx.is_closed());
        assert_eq!(
            &changes.borrow()[1..],
            &[On, Off(None), Problem("no input".into())]
        );
    });
}

#[test]
fn sleep_cancels_pending_and_running_capture_and_wake_never_restarts_it() {
    use glib::variant::ToVariant;

    check(|mic, changes| {
        let id = Uuid::new_v4();
        let machine = Machine::default();
        let pending = turn_on(mic, id, &machine);
        mic.prepare_for_sleep(&(true,).to_variant());
        assert!(pending.is_closed());
        assert!(changes.borrow().is_empty());

        let running = turn_on(mic, id, &machine);
        running
            .try_send(Ok((Bytes::from_static(b"sound"), Instant::now())))
            .unwrap();
        drain();
        mic.prepare_for_sleep(&(false,).to_variant());
        assert_eq!(mic.user(), Some(id));
        mic.prepare_for_sleep(&(true,).to_variant());
        assert!(running.is_closed());
        mic.prepare_for_sleep(&(false,).to_variant());
        drain();
        assert_eq!(mic.user(), None);
        assert_eq!(&*changes.borrow(), &[On, Off(None)]);
        assert_eq!(&*machine.0.borrow(), &["mi,1", "sound", "mi,0"]);
    });
}
