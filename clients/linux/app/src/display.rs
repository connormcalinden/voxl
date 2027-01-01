//! Which of a machine's displays is streamed, and its size. Mirrors web/src/client/
//! {resize,virtual}.ts.

use crate::session::Session;
use std::rc::Rc;
use voxl_client_core::protocol::Hello;

#[derive(Default)]
pub struct DisplayControl {}

impl DisplayControl {
    pub fn attach(&self, _session: &Rc<Session>) {}
    pub fn hello(&self, _hello: &Hello) {}
    pub fn failed(&self, _why: &str) {}
    pub fn disconnected(&self) {}
}
