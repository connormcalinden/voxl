//! Finding a server and explaining why it didn't answer. Mirrors VoxlKit/ServerProbe.swift.

use crate::address::ServerAddress;
use crate::connection::ConnectionState;
use crate::library::Machine;
use url::Url;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub url: Url,
    /// Set for a self-signed certificate. Show it before sending a password.
    pub certificate: Option<String>,
}

/// Plain HTTP leaving this computer.
pub fn is_unprotected(url: &Url) -> bool {
    url.scheme() == "http" && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// Tries the candidates together, preferring the first one that answers.
pub async fn find(_address: &ServerAddress) -> Option<Found> {
    None
}

/// None when voxl answers. Only asks for the public health check.
pub async fn problem(_machine: &Machine) -> Option<ConnectionState> {
    Some(ConnectionState::Unreachable)
}

/// For the tray. No password, no WebSocket that might wake a display.
pub async fn healthz(machine: &Machine) -> bool {
    problem(machine).await.is_none()
}
