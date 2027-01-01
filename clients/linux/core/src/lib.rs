//! The parts of the Linux client that have no user interface. No GTK and no system
//! libraries here, so it builds and tests on any Linux machine or Mac.
//!
//! Behaviour follows `clients/macos/VoxlKit`; each module names the Swift file it mirrors.

pub mod address;
pub mod bar;
pub mod clipboard;
pub mod connection;
pub mod exact;
pub mod files;
pub mod fit;
pub mod form;
pub mod grid;
pub mod http;
pub mod input;
pub mod keys;
pub mod library;
pub mod local;
pub mod names;
pub mod pacer;
pub mod probe;
pub mod protocol;
pub mod quic;
pub mod redact;
pub mod report;
pub mod secrets;
pub mod stream;
pub mod timing;
pub mod trust;
pub mod uplink;
pub mod upload;
pub mod wake;
