//! Plain observers for state on the main thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

type Callback<T> = Rc<dyn Fn(&T)>;

/// Calls every listener with each change. Listeners should hold `Weak`s, and read the
/// current state again rather than trust the order of changes.
pub struct Notifier<T> {
    listeners: RefCell<Vec<(u64, Callback<T>)>>,
    next: Cell<u64>,
}

impl<T> Default for Notifier<T> {
    fn default() -> Self {
        Self {
            listeners: RefCell::default(),
            next: Cell::new(0),
        }
    }
}

impl<T> Notifier<T> {
    pub fn connect(&self, f: impl Fn(&T) + 'static) -> u64 {
        let id = self.next.replace(self.next.get() + 1);
        self.listeners.borrow_mut().push((id, Rc::new(f)));
        id
    }
    pub fn disconnect(&self, id: u64) {
        self.listeners.borrow_mut().retain(|(i, _)| *i != id);
    }
    /// Listeners may connect, disconnect or emit meanwhile.
    pub fn emit(&self, change: &T) {
        let now: Vec<_> = self
            .listeners
            .borrow()
            .iter()
            .map(|(_, f)| f.clone())
            .collect();
        for f in now {
            f(change);
        }
    }
}
